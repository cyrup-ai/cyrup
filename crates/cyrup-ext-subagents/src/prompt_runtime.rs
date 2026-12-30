//! Child-side subagent prompt runtime — ports pi `runs/shared/subagent-prompt-runtime.ts`.
//!
//! # Why this module exists at all
//!
//! [`crate::exec::structured`] ports pi's ENTIRE parent-side structured-output mechanism —
//! `create_structured_output_runtime`, `read_structured_output`,
//! `cleanup_structured_output_runtime`, `structured_output_instruction`, the two env-var
//! constants, and the [`crate::exec::structured::StructuredOutputRuntime`] struct. Every one of
//! them had ZERO callers outside their own file. The mechanism was ported faithfully and wired to
//! nothing.
//!
//! What ran instead was `exec::structured::extract_structured_output_value`, a heuristic that
//! scanned the child's assistant messages for the newest fenced ```json block. That had no pi
//! counterpart, and it quietly contradicted the very rule `structured.rs` documents: pi's defining
//! property (`structured-output.ts:157-159`) is that a missing capture file is a HARD failure "EVEN
//! WHEN prose was produced". A fenced block IS prose, so cyrup was accepting exactly what pi
//! rejects — while its own doc comment claimed otherwise. That heuristic is now DELETED (SUBA-S01's
//! residual pass); the capture file this module writes is the only channel there is.
//!
//! # The mechanism (pi `subagent-prompt-runtime.ts:279-313`)
//!
//! The parent writes the declared JSON Schema to a private file and passes two env vars to the
//! child: [`STRUCTURED_OUTPUT_SCHEMA_ENV`] (where to read the schema) and
//! [`STRUCTURED_OUTPUT_CAPTURE_ENV`] (where to write the value). Child-side, this runtime reads
//! both, builds `{ type: "object", properties: { value: <schema> }, required: ["value"] }` as the
//! tool's parameters — so the model is constrained by the caller's real schema, not a freeform
//! blob — validates on call, writes the capture file, and returns `terminate: true` to end the
//! step. The parent then reads that file back.
//!
//! Nesting the schema under `value` moves it one JSON-Pointer level deeper, so
//! [`create_structured_output_tool_parameters`] also repoints every wrapper-relative `$ref`
//! (`#/$defs/X` -> `#/properties/value/$defs/X`) before advertising it. Validation still runs
//! against the RAW schema, whose pointers resolve against the caller's own root.
//!
//! # Why a SEPARATE extension rather than a third `RegistrationMode`
//!
//! A plain (non-fanout) subagent child attaches no subagents extension at all —
//! `subagent_extension_for_env` returns `None` for it, matching pi (`extension/index.ts:243-245` registers
//! nothing). So the `structured_output` tool cannot come from that extension without perturbing a
//! gate that is deliberately closed.
//!
//! pi has the same split and solves it the same way: `runs/shared/pi-args.ts:13` points at
//! `subagent-prompt-runtime.ts` as its OWN extension, loaded into the child independently of the
//! orchestrator surface. This module is that extension.
//!
//! # The rest of the file (the child-side PROMPT runtime)
//!
//! `subagent-prompt-runtime.ts` is not only the structured-output tool. Its two other exports are
//! what make a child behave like a child at all, and both were unported until now:
//!
//! * **`before_agent_start` → [`rewrite_subagent_prompt`]** (`:97-113,323-341`). The parent writes
//!   the persona's `inheritProjectContext` / `inheritSkills` decision and the fanout grant into the
//!   child's env (`runs/shared/pi-args.ts:215-216,181` @v0.34.0; cyrup `exec/mod.rs`'s
//!   [`INHERIT_PROJECT_CONTEXT_ENV`]/[`INHERIT_SKILLS_ENV`] + `child_role_env`). NOTHING read them
//!   child-side, so `inheritProjectContext: false` was a pure no-op: the child re-assembled its own
//!   system prompt from its own cwd and happily inherited every `AGENTS.md`/`CLAUDE.md` the persona
//!   had asked to be spared. And no child was ever TOLD it was a child, so a delegated worker that
//!   inherited orchestration history would cheerfully keep orchestrating — launching its own
//!   subagents, re-running the parent's fanout — because nothing in its prompt said not to.
//! * **`context` → [`strip_parent_only_subagent_messages`]** (`:141-159,317-321`). A forked child
//!   starts from the PARENT's conversation, which is full of parent-only orchestration bookkeeping:
//!   `subagent-notify` completions, slash-command results, control notices, and the parent's own
//!   `subagent` tool calls/results. Left in place, the child reads its own history as evidence that
//!   it is the orchestrator.
//!
//! [CYRUP-DELTA] Two section-boundary adaptations, both forced by cyrup's own system-prompt shape:
//!
//! 1. pi's `stripProjectContext`/`stripInheritedSkills` scan for markdown headers
//!    (`"\n\n# Project Context\n\n…"`, `"\n\nThe following skills provide…"`) and cut to whichever
//!    NEXT header appears first — a heuristic forced by pi's header-only sectioning. cyrup's
//!    assembler (`cyrup-session/src/prompt/{builder,skills_inject}.rs`) emits both sections with
//!    explicit CLOSING tags (`</project_context>`, `</available_skills>`), so the port cuts on the
//!    real delimiters instead of guessing where a section ends. Same intent, exact boundaries.
//! 2. pi's `stripSubagentOrchestrationSkill` (`:83-87`, called UNCONDITIONALLY at `:108`) deletes
//!    the `pi-subagents` skill entry from an inherited prompt. It matches two shapes: pi's
//!    attribute form `<skill name="pi-subagents" …>…</skill>`, and the nested form whose body
//!    contains `<name>pi-subagents</name>`. cyrup's assembler emits ONLY the nested form
//!    (`cyrup-session/src/prompt/skills_inject.rs:34-46`), so [`strip_subagent_orchestration_skill`]
//!    ports the second replace and omits the first — there is no attribute form to match.
//!
//!    An earlier revision of this comment claimed the port was dead code because "this crate has no
//!    `skills/` directory and registers no skill". That was FALSE on both counts even when it was
//!    written: `crates/cyrup-ext-subagents/resources/skills/pi-subagents/SKILL.md` is a 58 KB file
//!    that has always shipped here, and it is now registered through the extension's
//!    `resources_discover` contribution (`extension.rs`), so a parent session's
//!    `<available_skills>` block genuinely carries a `pi-subagents` entry and a forked child
//!    genuinely inherits it. Stripping it is exactly what stops a delegated worker from reading its
//!    own prompt as a licence to orchestrate.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use cyrup_agent::AgentMessage;
use cyrup_core::tool::ExecMode;
use cyrup_core::{
    CancelToken, Content, ExtensionId, TerminateHint, Tool, ToolCallId, ToolError, ToolResult,
    ToolUpdateSink,
};
use cyrup_ext::native::{HostCtx, InitApi, NativeExtension};
use cyrup_ext::{EventKind, EventPatch, ExtError, HookOutcome, HostEvent};

use crate::exec::structured::{
    STRUCTURED_OUTPUT_CAPTURE_ENV, STRUCTURED_OUTPUT_INSTRUCTION, STRUCTURED_OUTPUT_SCHEMA_ENV,
    validate_structured_output,
};
use crate::spawn::nested_events::FANOUT_CHILD_ENV;

/// The extension id this child-side runtime registers under. Distinct from the orchestrator
/// extension's `subagents` id — the two never coexist in one process (a plain child gets only this
/// one; a root orchestrator gets only that one), but they are separate extensions, not two modes
/// of the same one.
pub const PROMPT_RUNTIME_EXTENSION_ID: &str = "subagent-prompt-runtime";

/// The tool name the child must call, and which
/// [`crate::exec::structured::STRUCTURED_OUTPUT_MISSING_ERROR`] names when it was never called.
pub const STRUCTURED_OUTPUT_TOOL_NAME: &str = "structured_output";

// =================================================================================================
// G90 — the CHILD half of `action: "steer"` (pi `registerSteeringInbox`,
// `runs/shared/subagent-prompt-runtime.ts:328-470` @v0.43.0)
// =================================================================================================

/// The env var carrying this child's own steer inbox directory — pi `SUBAGENT_STEER_INBOX_ENV`
/// (`runs/shared/pi-args.ts:32`, value `PI_SUBAGENT_STEER_INBOX`), written by the spawn plan from
/// [`crate::exec::RunOptions::steer_inbox_dir`].
///
/// Declared HERE, on the reader, and aliased by the writer (`exec/mod.rs`), matching the existing
/// convention this module already sets for `INHERIT_PROJECT_CONTEXT_ENV`/`INHERIT_SKILLS_ENV`: two
/// independently-spelled copies of a cross-process contract silently drifting apart is exactly the
/// write-only-flag defect the aliasing exists to prevent — and it is precisely the defect this
/// whole feature had, in its worse form: the parent wrote steer requests to disk and NO env var
/// existed at all, so nothing in the crate ever read them in production.
pub const STEER_INBOX_ENV: &str = "CYRUP_SUBAGENT_STEER_INBOX";

/// SUBA-096 — the parent's fast-mode hand-off: `"1"` when this child's effective `fast` is `true`
/// (step > call > agent) and its model passed the allowlist
/// (`crate::exec::spawn_plan`'s fast-mode gate). pi loads a separate child extension for the same
/// decision (`runs/shared/fast-mode-extension.ts`, added to the launch by
/// `resolveFastModeExtension`, `child-tool-plan.ts:151-163` @v0.68.0); cyrup's children already run
/// this one native runtime, so the decision travels as an env var and arms one more handler here.
pub const FAST_MODE_ENV: &str = "CYRUP_SUBAGENT_FAST";

/// SUBA-049 — where this child publishes its steering capability once, at start. pi
/// `SUBAGENT_STEER_CAPABILITY_ENV` (`runs/shared/pi-args.ts:101`, value
/// `PI_SUBAGENT_STEER_CAPABILITY`), read at `subagent-prompt-runtime.ts:334`.
pub const STEER_CAPABILITY_ENV: &str = "CYRUP_SUBAGENT_STEER_CAPABILITY";

/// SUBA-049 — where this child writes one [`crate::background::control::SteerAck`] per consumed or
/// refused request. pi `SUBAGENT_STEER_ACK_DIR_ENV` (`runs/shared/pi-args.ts:102`, value
/// `PI_SUBAGENT_STEER_ACK_DIR`), read at `subagent-prompt-runtime.ts:335`.
///
/// Declared here, on the reader, for the same reason [`STEER_INBOX_ENV`] is — and with the same
/// history behind the convention: the request half of this channel spent an entire release as a
/// write-only file drop because the writer and the reader never shared a constant.
pub const STEER_ACK_DIR_ENV: &str = "CYRUP_SUBAGENT_STEER_ACK_DIR";

/// How often the child re-checks its inbox. pi `setInterval(flush, 250)`
/// (`subagent-prompt-runtime.ts:432`).
///
/// Upstream ALSO installs an `fs.watch` on the directory (`:232`) and treats the interval as the
/// portable safety net. cyrup keeps only the interval: this crate's own `notify`-based watcher is
/// built for run-level status files, the inbox is a directory of tiny files written at human
/// pace, and 250 ms is already upstream's own worst-case latency bound — a watcher would improve
/// the best case and add a second, racier code path to the one seam whose failure mode is
/// "guidance silently never arrives".
const STEER_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// pi `formatSteerMessage` (`subagent-prompt-runtime.ts:271-304` @v0.43.0) — the exact text the
/// child's model sees. Kept verbatim (including the trailing "do not restart" instruction, which is
/// what stops a steered child from throwing away the work it has already done).
///
/// `[CYRUP-DELTA]` stale against the pin: upstream now heads a follow-up `Queued follow-up from
/// the parent orchestrator:` (`request.mode === "follow_up"`, `subagent-prompt-runtime.ts:362-370`
/// @ad11b7ab); this always says "Mid-run steering". Filed as `SUBA-243`.
#[must_use]
pub fn format_steer_message(request: &crate::background::control::SteerRequest) -> String {
    format!(
        "Mid-run steering from the parent orchestrator:\n\n{}\n\nIncorporate this guidance at the \
         next safe point. Do not restart the task unless the guidance explicitly asks you to.",
        request.message
    )
}

/// The child-side steering inbox: pi's `registerSteeringInbox` closure state, as a struct.
///
/// # Why this exists at all
///
/// `action: "steer"` was a DEAD LETTER. The parent validated a request, the detached runner routed
/// it into `<run_dir>/control/steer-targets/<i>/` — and nothing anywhere read that directory in
/// production, nor did any env var tell a child it existed. The tool's own success text conceded
/// as much ("Delivery requires a live Cyrup child session that supports mid-run steering"); there
/// was no such session, because nothing had been written to make one.
///
/// The seam is `cyrup_ext::host::HostServices::send_user_message` — pi
/// `pi.sendUserMessage(text, { deliverAs })` itself, live-implemented in
/// `cyrup-session-svc/src/host_services.rs` as an item on the session's injection pump
/// (`session/mod.rs` `drive_injections` → `run_user_messages` → `AgentSession::prompt_with`). So
/// the `input` handlers see every steer; an IDLE child starts a run through the full lifecycle
/// (`before_agent_start` included, so the child's permission shaping and prompt rewrite apply to
/// the steered turn); a BUSY child has a steer queued onto its live run (mid-run) and a follow-up
/// onto the session's follow-up queue. `NativeExtension::set_host_services`
/// (`cyrup-ext/src/native.rs:449`) is how a native extension is handed the backend.
///
/// It used to be `HostServices::inject_message(…, custom_type: None, …, trigger_turn: true)`,
/// which is NOT that: the pump runs such a message as a turn of its own at the next idle edge
/// through `AgentSession::run_injection`, skipping `input` and `before_agent_start` (pi's own
/// `_runAgentPrompt` bypass, pi#5581 — the ICOM-084 defect class), and never steers a busy run; the
/// follow-up release went with `trigger_turn: false`, which appended the guidance with no turn, so
/// the model never answered it.
///
/// # Lifecycle (pi `:199-258`)
///
/// * `session_start` → [`Self::start`]: create the directory, arm the 250 ms poller.
/// * any of `message_start`/`message_update`/`message_end`/`tool_execution_start`/
///   `tool_execution_end`/`turn_end` → [`Self::activate`]: start (idempotent), set `can_steer`,
///   flush now. Upstream's `canSteer` gate is what keeps guidance from being injected into a
///   session that has not begun a turn yet; cyrup adds the same gate for the same reason, plus one
///   of its own — [`Self::services`] is late-bound, so a flush before `set_host_services` has
///   nothing to inject into.
/// * `session_shutdown` → [`Self::dispose`]: stop the poller. A request still on disk stays on
///   disk, which is correct: it was never delivered.
pub struct SteeringInbox {
    /// `<run_dir>/control/steer-targets/<flatIndex>/` for THIS child.
    dir: PathBuf,
    /// SUBA-049 — `<run_dir>/control/steer-acks/<flatIndex>/` for THIS child, from
    /// [`STEER_ACK_DIR_ENV`]. `None` reproduces upstream's own `if (!ackDir … ) return;`
    /// (`subagent-prompt-runtime.ts:349`): the child still delivers, it just does not report.
    ack_dir: Option<PathBuf>,
    /// SUBA-049 — `<run_dir>/control/steer-capabilities/<flatIndex>.json`, from
    /// [`STEER_CAPABILITY_ENV`]. `None` degrades the same way.
    capability_path: Option<PathBuf>,
    /// SUBA-049 — this child's flat index, which every ack and the capability record carry so the
    /// parent can tell WHICH child of a fan-out answered. pi reads it from
    /// `SUBAGENT_CHILD_INDEX_ENV` (`subagent-prompt-runtime.ts:337`).
    child_index: usize,
    /// The late-bound capability backend (`NativeExtension::set_host_services`). `None` until the
    /// host binds it, and on a headless/default host it is bound to a backend whose
    /// `send_user_message` denies — both of which degrade to "no steering", never to a panic.
    services: std::sync::Mutex<Option<Arc<dyn cyrup_ext::host::HostServices>>>,
    state: std::sync::Mutex<SteeringInboxState>,
}

/// SUBA-049 — one follow-up request parked until a turn boundary (pi's `queued` array entry,
/// `subagent-prompt-runtime.ts:339`).
#[derive(Clone, Debug)]
struct QueuedFollowUp {
    request: crate::background::control::SteerRequest,
    /// pi `ready` (`:339`): a follow-up queued DURING a turn is not eligible at that same turn's
    /// start — it becomes ready at the turn's END. Without this flag a mid-turn `follow_up` would
    /// be delivered by the very turn it was meant to follow.
    ready: bool,
}

/// Clears [`SteeringInboxState::flushing`] on every exit from [`SteeringInbox::flush`], including a
/// future-drop.
///
/// Upstream's `flush` is a SYNCHRONOUS `(): void` whose whole body sits in
/// `try { … } finally { flushing = false; }` (`subagent-prompt-runtime.ts:381-413`), so the latch
/// cannot outlive the call. cyrup's port is `async` and awaits at every `acknowledge`, at
/// `consume_steer_requests_from_dir` and at the write-back — and a Rust future can be dropped at any
/// one of them (the caller is an event handler; the runtime also drives `flush` from the poll task).
/// A plain fall-through assignment therefore reproduces the `try` and NOT the `finally`: one dropped
/// flush would latch `flushing = true` forever, every later flush would take the `:534` early
/// return, and the inbox would go permanently deaf — silently, since the requests keep being
/// consumed off disk but never acknowledged, so the parent's `await_steer_ack` only ever times out
/// to `pending`. This guard is that `finally`.
struct FlushGuard<'a> {
    state: &'a std::sync::Mutex<SteeringInboxState>,
}

impl Drop for FlushGuard<'_> {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .flushing = false;
    }
}

#[derive(Default)]
struct SteeringInboxState {
    /// pi `canSteer` (`:199`): set by the first turn-lifecycle event. Until then the session has no
    /// live turn to steer.
    can_steer: bool,
    /// pi `started` (`:202`): the poller is armed exactly once.
    started: bool,
    /// pi `disposed` (`:200`).
    disposed: bool,
    /// pi `flushing` (`:201`): re-entrancy guard. `consume_steer_requests_from_dir` DELETES each
    /// request as it reads it, so two overlapping flushes could not double-deliver — but they
    /// could interleave two orderings of one queue, and ordering is the one property the
    /// `(ts, id)` sort exists to guarantee.
    flushing: bool,
    /// SUBA-049 / pi `inTurn` (`:343`): whether an assistant turn is currently in flight. This is
    /// the whole of what `mode: "auto"` branches on.
    in_turn: bool,
    /// SUBA-049 / pi `queued` (`:339`): follow-ups parked for a turn boundary, capped at
    /// [`crate::background::control::MAX_STEER_QUEUE_SIZE`].
    queued: Vec<QueuedFollowUp>,
}

impl SteeringInbox {
    #[must_use]
    fn new(
        dir: PathBuf,
        ack_dir: Option<PathBuf>,
        capability_path: Option<PathBuf>,
        child_index: usize,
    ) -> Self {
        Self {
            dir,
            ack_dir,
            capability_path,
            child_index,
            services: std::sync::Mutex::new(None),
            state: std::sync::Mutex::new(SteeringInboxState::default()),
        }
    }

    /// SUBA-049 / pi's `acknowledge` closure (`subagent-prompt-runtime.ts:348-358`).
    ///
    /// A write failure is swallowed exactly as upstream's is: the acknowledgment is a diagnostic
    /// channel, and a child that cannot report must still deliver. Its absence is what the parent's
    /// acknowledgment timeout already covers.
    async fn acknowledge(
        &self,
        request: &crate::background::control::SteerRequest,
        state: crate::background::control::SteerAckState,
        message: &str,
        delivery_status: Option<crate::background::control::SteerDeliveryStatus>,
    ) {
        let Some(dir) = self.ack_dir.as_deref() else {
            return;
        };
        let ack = crate::background::control::SteerAck {
            kind: "steer-ack".to_string(),
            protocol_version: 1,
            request_id: request.id.clone(),
            index: self.child_index,
            state,
            message: message.to_string(),
            ts: crate::time::now_epoch_millis(),
            delivery_status,
        };
        let _ = crate::background::control::write_steer_ack_at(dir, &ack).await;
    }

    /// SUBA-049 / pi's `publishCapability` closure (`subagent-prompt-runtime.ts:360-363`).
    ///
    /// Republished on every `activate`, not only at `start`, and the reason is a Rust-side ordering
    /// fact rather than a preference: `NativeExtension::set_host_services` is LATE-BOUND, so at
    /// `session_start` this child genuinely does not yet know whether it can be steered. Upstream's
    /// `canSteer` is decidable at registration because `pi.sendUserMessage` either exists or does
    /// not. Publishing once here would therefore pin `supported: false` on every child that can in
    /// fact be steered — the exact inversion of what the record is for.
    ///
    /// [CYRUP-DELTA: republish cadence only. The record shape, the path and the semantics are pi's.]
    async fn publish_capability(&self) {
        let Some(path) = self.capability_path.as_deref() else {
            return;
        };
        let supported = self
            .services
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        let capability = crate::background::control::SteerCapability {
            kind: "steer-capability".to_string(),
            protocol_version: 1,
            index: self.child_index,
            pid: std::process::id(),
            ready_at: crate::time::now_epoch_millis(),
            supported,
        };
        let _ = crate::background::control::write_steer_capability_at(path, &capability).await;
    }

    /// The inbox this child watches — exposed for tests and diagnostics.
    #[must_use]
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    fn bind_services(&self, services: Arc<dyn cyrup_ext::host::HostServices>) {
        let mut slot = self
            .services
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(services);
    }

    /// pi `start` (`:223-239`): create the directory, then arm the poller ONCE.
    ///
    /// A directory-creation failure returns without arming, exactly as upstream's `try/catch`
    /// around `mkdirSync` returns without setting `started` — a child that cannot see its inbox
    /// must not spin a poller against a path that will never exist.
    fn start(self: &Arc<Self>) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.started || state.disposed {
                return;
            }
            if std::fs::create_dir_all(&self.dir).is_err() {
                return;
            }
            state.started = true;
        }
        let inbox = Arc::clone(self);
        tokio::spawn(async move {
            // SUBA-049 / pi `start`'s `publishCapability()` (`subagent-prompt-runtime.ts:227`):
            // announce this child BEFORE the first poll, so a parent that steers immediately finds
            // a capability record rather than an empty directory it cannot interpret. Done on the
            // poller task because `start` is sync (it is called from a sync `session_start` arm)
            // and the write is async.
            inbox.publish_capability().await;
            loop {
                tokio::time::sleep(STEER_POLL_INTERVAL).await;
                if inbox
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .disposed
                {
                    return;
                }
                inbox.flush().await;
            }
        });
    }

    /// pi `activate` (`:240-245`): start, allow steering, flush immediately. Called from every
    /// turn-lifecycle event so guidance lands at the first safe point rather than up to one poll
    /// interval later.
    async fn activate(self: &Arc<Self>) {
        self.start();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.disposed {
                return;
            }
            state.can_steer = true;
        }
        self.publish_capability().await;
        self.flush().await;
    }

    /// SUBA-049 / pi's `turn_start` handler (`subagent-prompt-runtime.ts:447-454` @v0.43.0): a turn
    /// is now in flight, and exactly ONE ready follow-up is acknowledged `delivered` by it.
    ///
    /// Acknowledged, not sent: the message itself went to the session at [`Self::flush`] time as
    /// `sendUserMessage(text, { deliverAs: "followUp" })` (pi `:386`), so the SESSION's follow-up
    /// queue is what holds it until the run would otherwise stop. This handler is upstream's
    /// bookkeeping for when that delivery happened, one entry per boundary (`queued.splice(next,
    /// 1)`).
    pub async fn on_turn_start(self: &Arc<Self>) {
        let released = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.disposed {
                return;
            }
            state.in_turn = true;
            state
                .queued
                .iter()
                .position(|entry| entry.ready)
                .map(|at| state.queued.remove(at))
        };
        if let Some(entry) = released {
            self.acknowledge(
                &entry.request,
                crate::background::control::SteerAckState::Delivered,
                "Cyrup delivered the queued follow-up at a turn boundary.",
                Some(crate::background::control::SteerDeliveryStatus::Delivered),
            )
            .await;
        }
        self.activate().await;
    }

    /// SUBA-049 / pi's `turn_end` handler (`subagent-prompt-runtime.ts:458-462`): the turn is over,
    /// so every parked follow-up becomes eligible for the NEXT one.
    pub async fn on_turn_end(self: &Arc<Self>) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.disposed {
                return;
            }
            state.in_turn = false;
            for entry in &mut state.queued {
                entry.ready = true;
            }
        }
        self.activate().await;
    }

    /// pi `dispose` (`:252-258`) plus SUBA-049's `session_shutdown` acknowledgment sweep
    /// (`subagent-prompt-runtime.ts:465-469`): every follow-up still parked when the run ends is
    /// reported `failed`, because it was never delivered.
    ///
    /// This is the acknowledgment that makes the whole channel honest. Without it a `follow_up`
    /// steer against a child that finished before its next turn boundary would have been
    /// acknowledged `queued` and then silently vanished — a fire-and-forget outcome wearing a
    /// receipt.
    pub async fn dispose(&self) {
        let queued = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.disposed = true;
            state.can_steer = false;
            state.in_turn = false;
            std::mem::take(&mut state.queued)
        };
        for entry in queued {
            self.acknowledge(
                &entry.request,
                crate::background::control::SteerAckState::Failed,
                "Run ended before queued follow-up delivery.",
                Some(crate::background::control::SteerDeliveryStatus::Queued),
            )
            .await;
        }
    }

    /// pi `flush` (`:205-222`): drain the inbox in `(ts, id)` order and inject each request into
    /// the live session.
    ///
    /// On an injection failure the failed request is acknowledged `failed` and the requests AFTER
    /// it are written back to the inbox, then the drain stops (pi `:389-392`, whose write-back loop
    /// is over `requests.slice(index + 1)`). This is what makes the hand-off lossless across a
    /// transient host error:
    /// `consume_steer_requests_from_dir` removes each file as it reads it, so without the write-back
    /// a single failed inject would silently discard the rest of the queue.
    ///
    /// SUBA-049: every path out of this loop now writes exactly one
    /// [`crate::background::control::SteerAck`]. That is the invariant — a request that was
    /// consumed and not acknowledged is the fire-and-forget bug this item was filed for.
    async fn flush(&self) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.disposed || state.flushing || !state.can_steer {
                return;
            }
            state.flushing = true;
        }
        // pi's `finally { flushing = false; }` (`:411-413`). Armed the instant the latch is set and
        // BEFORE the first `.await`, so no drop point between here and the end of the body can
        // strand it. See [`FlushGuard`].
        let _flush_guard = FlushGuard { state: &self.state };

        let services = self
            .services
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();

        let requests = crate::background::control::consume_steer_requests_from_dir(&self.dir).await;
        for (index, request) in requests.iter().enumerate() {
            // SUBA-049 / pi `:370-372`. The `canSteer` half of upstream's guard is cyrup's
            // "`set_host_services` never bound a backend": both mean the child has no way to reach
            // its own session. Before this the request was simply dropped on the floor and the tool
            // still answered success.
            //
            // [CYRUP-DELTA: "Pi" -> "Cyrup" in the sentence, matching this crate's standing rebrand
            // of upstream's product noun in user-facing text — the same substitution
            // `STEER_FOREGROUND_RUN_REFUSAL` already carries.]
            let Some(services) = services.clone() else {
                self.acknowledge(
                    request,
                    crate::background::control::SteerAckState::Failed,
                    "Child Cyrup session does not support sendUserMessage steering.",
                    None,
                )
                .await;
                continue;
            };

            // pi `:374-375` @v0.43.0: `follow_up` always goes as a follow-up; `auto` does only
            // when a turn is already in flight; `steer` (and an absent mode) always steers.
            let requested_mode = request
                .mode
                .unwrap_or(crate::background::control::SteerDeliveryMode::Steer);
            let in_turn = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .in_turn;
            let park = matches!(
                requested_mode,
                crate::background::control::SteerDeliveryMode::FollowUp
            ) || (matches!(
                requested_mode,
                crate::background::control::SteerDeliveryMode::Auto
            ) && in_turn);

            let delivery = if park {
                // pi `:376-380`: the cap is enforced BEFORE the message is accepted, and a request
                // over it is acknowledged `failed` with this exact sentence rather than silently
                // discarded. This is the item's own Verify.
                let full = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .queued
                    .len()
                    >= crate::background::control::MAX_STEER_QUEUE_SIZE;
                if full {
                    self.acknowledge(
                        request,
                        crate::background::control::SteerAckState::Failed,
                        &format!(
                            "Follow-up queue is full ({} messages).",
                            crate::background::control::MAX_STEER_QUEUE_SIZE
                        ),
                        None,
                    )
                    .await;
                    continue;
                }
                cyrup_ext::InputStreamingBehavior::FollowUp
            } else {
                cyrup_ext::InputStreamingBehavior::Steer
            };

            // pi `:386`: `sendUserMessage(formatted, { deliverAs: delivery })` — i.e. `prompt`,
            // through `HostServices::send_user_message`: the `input` handlers see it; an IDLE child
            // starts a run through the full lifecycle (`before_agent_start` included, so the
            // child's permission shaping and prompt rewrite apply to the steered turn); a BUSY
            // child has it queued onto the live run — mid-run for a steer, after the run's work for
            // a follow-up (the session's own follow-up queue, which is what keeps a follow-up out
            // of the turn already in flight).
            //
            // NOT `inject_message(…, None, …, trigger_turn)`: that runs the message as a turn of
            // its own at the next idle edge via `run_injection`, skipping `input` and
            // `before_agent_start` (pi `_runAgentPrompt`, pi#5581) and never steering a busy run;
            // and with `trigger_turn: false` (the old follow-up release) it appended the guidance
            // with no turn at all, so the model never answered it.
            match services.send_user_message(&format_steer_message(request), Some(delivery)) {
                Ok(()) => {
                    // SUBA-049 / pi `:405-411`. Upstream can only report this once its own `input`
                    // event correlates the injected text back to the request; cyrup's
                    // `send_user_message` reports acceptance synchronously at the call, so the
                    // acknowledgment is written here.
                    //
                    // [CYRUP-DELTA: no `input`-event round trip. Upstream needs the correlation
                    // because `pi.sendUserMessage` returns before the host has accepted; the
                    // `HostServices` seam does not, so the two-phase `pending` map has no work to
                    // do and would only introduce a window in which an accepted steer is
                    // unacknowledged.]
                    if park {
                        {
                            let mut state = self
                                .state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            // Queued DURING a turn -> not eligible until that turn ends (pi
                            // `ready: !inTurn`, `:404`).
                            let ready = !state.in_turn;
                            state.queued.push(QueuedFollowUp {
                                request: request.clone(),
                                ready,
                            });
                        }
                        self.acknowledge(
                            request,
                            crate::background::control::SteerAckState::Queued,
                            "Cyrup queued the correlated follow-up input.",
                            Some(crate::background::control::SteerDeliveryStatus::Queued),
                        )
                        .await;
                    } else {
                        self.acknowledge(
                            request,
                            crate::background::control::SteerAckState::Delivered,
                            "Cyrup accepted the correlated steering input.",
                            Some(crate::background::control::SteerDeliveryStatus::Delivered),
                        )
                        .await;
                    }
                }
                Err(error) => {
                    // pi `:387-392`: report the failure with the host's own message, put the
                    // UNDELIVERED remainder back, and stop the drain.
                    self.acknowledge(
                        request,
                        crate::background::control::SteerAckState::Failed,
                        &error.to_string(),
                        None,
                    )
                    .await;
                    for pending in requests.get(index + 1..).unwrap_or_default() {
                        let _ = crate::background::control::write_steer_request_to_dir(
                            &self.dir, pending,
                        )
                        .await;
                    }
                    break;
                }
            }
        }

        // `flushing` is cleared by `_flush_guard`'s `Drop`, which also covers the drop paths a
        // trailing assignment here would miss.
    }
}

/// pi's exact tool description (`subagent-prompt-runtime.ts:299`).
const STRUCTURED_OUTPUT_TOOL_DESCRIPTION: &str =
    "Submit the required final structured output for this subagent step. This terminates the step.";

/// Child env flag: whether this subagent inherits the parent's project-context files
/// (`AGENTS.md`/`CLAUDE.md`) — pi `SUBAGENT_INHERIT_PROJECT_CONTEXT_ENV`
/// (`subagent-prompt-runtime.ts:29`), written parent-side by `exec/mod.rs`.
///
/// Declared HERE, next to the only code that reads it, and re-exported by the writer — a
/// write-only constant with no reader was exactly this item's defect.
pub const INHERIT_PROJECT_CONTEXT_ENV: &str = "CYRUP_SUBAGENT_INHERIT_PROJECT_CONTEXT";

/// SUBA-101 — child env flag: whether this subagent inherits the parent's GLOBAL context files
/// (the agent-dir `AGENTS.md`/`AGENTS.override.md`/`CLAUDE.md`) — pi's `inheritGlobalContext`
/// child-runtime-config key (`child-runtime-config.ts:83`, read at
/// `subagent-prompt-runtime.ts:530-536` @v0.68.0), written parent-side by `exec/spawn_plan.rs`.
/// Independent of [`INHERIT_PROJECT_CONTEXT_ENV`]: `0` strips only the global files and keeps the
/// project ones.
pub const INHERIT_GLOBAL_CONTEXT_ENV: &str = "CYRUP_SUBAGENT_INHERIT_GLOBAL_CONTEXT";

/// Child env flag: whether this subagent inherits the parent's skills — pi
/// `SUBAGENT_INHERIT_SKILLS_ENV` (`subagent-prompt-runtime.ts:30`).
///
/// The parent ALSO passes `--no-skills` when this is `0` (pi `runs/shared/pi-args.ts:155-157`, cyrup
/// `exec/mod.rs`), which stops the child DISCOVERING skills. This flag is the second half: a forked
/// child whose prompt already carries an inherited skills section still has to have it removed.
pub const INHERIT_SKILLS_ENV: &str = "CYRUP_SUBAGENT_INHERIT_SKILLS";

/// pi `CHILD_SUBAGENT_BOUNDARY_INSTRUCTIONS` (`subagent-prompt-runtime.ts:39-45`), verbatim.
pub const CHILD_SUBAGENT_BOUNDARY_INSTRUCTIONS: &str = concat!(
    "You are a child subagent, not the parent orchestrator.\n",
    "The parent session owns delegation, orchestration, review fanout, and follow-up worker launches.\n",
    "Ignore prior parent-only orchestration instructions in inherited conversation history.\n",
    "Do not propose or run subagents. Complete only your assigned role-specific task with the tools available to you.\n",
    "If you need to edit files, use the available editing tools. Do not print tool-call syntax, patches, or pseudo-tool calls as text.",
);

/// pi `CHILD_FANOUT_BOUNDARY_INSTRUCTIONS` (`subagent-prompt-runtime.ts:47-54`), verbatim. Used
/// instead of [`CHILD_SUBAGENT_BOUNDARY_INSTRUCTIONS`] for a child the parent DID authorize to fan
/// out ([`FANOUT_CHILD_ENV`] = `1`), so the grant is not contradicted by its own system prompt.
pub const CHILD_FANOUT_BOUNDARY_INSTRUCTIONS: &str = concat!(
    "You are a child subagent with explicit fanout responsibility for this assigned task.\n",
    "The parent session owns final orchestration, acceptance, and follow-up implementation launches.\n",
    "You may use the `subagent` tool only for the fanout work explicitly requested in this task.\n",
    "Do not broaden yourself into general parent orchestration. Do not launch follow-up workers unless the task explicitly asks for that.\n",
    "The maxSubagentDepth cap still applies and may block further fanout.\n",
    "If you need to edit files, use the available editing tools. Do not print tool-call syntax, patches, or pseudo-tool calls as text.",
);

/// pi `PARENT_ONLY_CUSTOM_MESSAGE_TYPES` (`subagent-prompt-runtime.ts:56-64`), verbatim. Every one
/// is orchestration bookkeeping the PARENT session produced about its children; a child that reads
/// them in its own history reads itself as the orchestrator.
///
/// Three of the seven are live cyrup producers today — `"subagent-notify"`
/// (`background/watch.rs`), `"subagent-slash-result"` (`registration/cost.rs`) and
/// `"subagent_control_notice"` (`tui/notices.rs`) — and the rest are kept because this is a POLICY
/// list, not an inventory: a forked child's inherited history can carry any customType a past
/// (or upstream-compatible) session wrote, and each of these is parent-only wherever it came from.
const PARENT_ONLY_CUSTOM_MESSAGE_TYPES: &[&str] = &[
    "subagent-orchestration-instructions",
    "subagent-slash-result",
    "subagent-slash-text-result",
    "subagent-notify",
    "subagent_control_notice",
    "subagent-control",
    "subagent-control-notice",
];

/// The orchestration tool a child must not read itself as having called
/// (`crate::extension::TOOL_NAME`; pi keys the same filters on the literal `"subagent"`,
/// `subagent-prompt-runtime.ts:124,129` @v0.34.0).
const SUBAGENT_TOOL_NAME: &str = "subagent";

/// Opening delimiter of cyrup's project-context section: the tag `cyrup-session/src/prompt/builder.rs`
/// wraps the section in (pi `system-prompt.ts:177`). See the module doc's [CYRUP-DELTA] 1.
const PROJECT_CONTEXT_OPEN: &str = "<project_context>";
/// Closing delimiter of cyrup's project-context section.
const PROJECT_CONTEXT_CLOSE: &str = "</project_context>";
/// Opening tag of cyrup's skills section (`cyrup-session/src/prompt/builder.rs`: every section but
/// the preamble is `<name>\n…\n</name>`, pi `system-prompt.ts:177`).
///
/// This used to be `"Available skills (open the SKILL.md with the read tool to use one):"`, a line the
/// builder has never written (its skills text opens "The following skills provide specialized
/// instructions…", and since the sections it is inside `<skills>`), so `inheritSkills: false` cut
/// nothing from a real prompt: the unit tests built their prompt from this constant.
const SKILLS_OPEN: &str = "<skills>";
/// Closing tag of cyrup's skills section.
const SKILLS_CLOSE: &str = "</skills>";

/// What [`rewrite_subagent_prompt`] was told about this child (pi's three `readBooleanEnv` results
/// plus the structured-output presence check, `subagent-prompt-runtime.ts:111,330-338` @v0.34.0).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptRewriteOptions {
    /// `false` strips the inherited project-context section (pi `inheritProjectContext ?? true`).
    pub inherit_project_context: bool,
    /// SUBA-101 — `false` strips only the GLOBAL context files (the agent dir's
    /// `AGENTS.md`/`AGENTS.override.md`/`CLAUDE.md`) out of the project-context section, keeping
    /// every project file (pi `inheritGlobalContext ?? true`, `subagent-prompt-runtime.ts:536`
    /// @v0.68.0; applied by [`strip_global_context`]).
    pub inherit_global_context: bool,
    /// SUBA-101 — the GLOBAL agent dir the global strip compares against (pi `getAgentDir()`):
    /// the dir this child's env resolves (`prompt_runtime_from_env` sets it from the same lookup
    /// the rest of the runtime uses). `None` falls back to [`crate::paths::agent_dir`].
    pub global_agent_dir: Option<PathBuf>,
    /// `false` strips the inherited skills section (pi `inheritSkills ?? true`).
    pub inherit_skills: bool,
    /// `true` selects [`CHILD_FANOUT_BOUNDARY_INSTRUCTIONS`] over
    /// [`CHILD_SUBAGENT_BOUNDARY_INSTRUCTIONS`] (pi `fanoutChild === true`).
    pub fanout_child: bool,
    /// Whether the structured-output capture var is set, which appends
    /// [`STRUCTURED_OUTPUT_INSTRUCTION`] under the boundary block (pi `:111`).
    pub structured_output: bool,
}

impl Default for PromptRewriteOptions {
    /// pi's own defaults for a var that is present-but-unreadable: inherit everything, plain child.
    fn default() -> Self {
        Self {
            inherit_project_context: true,
            inherit_global_context: true,
            global_agent_dir: None,
            inherit_skills: true,
            fanout_child: false,
            structured_output: false,
        }
    }
}

/// pi `readBooleanEnv` (`subagent-prompt-runtime.ts:70-132`): an ABSENT var is `None` (the caller's
/// default applies); a present var is `false` only for the exact string `"0"`, true otherwise.
fn read_boolean_env(get: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<bool> {
    get(name).map(|value| value != "0")
}

/// Excise `open …  close` (inclusive of both delimiters, and of the blank line the assembler emits
/// before the section) from `prompt`. Returns the input unchanged when either delimiter is absent
/// or they appear out of order — a prompt that does not contain the section is already correct.
fn strip_delimited_section(prompt: &str, open: &str, close: &str) -> String {
    let Some(start) = prompt.find(open) else {
        return prompt.to_string();
    };
    let Some(head) = prompt.get(..start) else {
        return prompt.to_string();
    };
    let Some(rest) = prompt.get(start..) else {
        return prompt.to_string();
    };
    let Some(close_at) = rest.find(close) else {
        return prompt.to_string();
    };
    let end = start.saturating_add(close_at).saturating_add(close.len());
    let Some(tail) = prompt.get(end..) else {
        return prompt.to_string();
    };
    // The assembler separates sections with a blank line; leaving it behind would accumulate
    // stray whitespace exactly where pi's header-anchored slice leaves none.
    let head = head.trim_end_matches(['\n', '\r', ' ', '\t']);
    let mut out = String::with_capacity(head.len().saturating_add(tail.len()));
    out.push_str(head);
    out.push_str(tail);
    out
}

/// pi `stripProjectContext` (`subagent-prompt-runtime.ts:145-150`), on cyrup's delimiters.
#[must_use]
pub fn strip_project_context(prompt: &str) -> String {
    strip_delimited_section(prompt, PROJECT_CONTEXT_OPEN, PROJECT_CONTEXT_CLOSE)
}

/// pi `stripInheritedSkills` (`subagent-prompt-runtime.ts:152-157`), on cyrup's delimiters.
#[must_use]
pub fn strip_inherited_skills(prompt: &str) -> String {
    strip_delimited_section(prompt, SKILLS_OPEN, SKILLS_CLOSE)
}

/// Opening tag of one context file inside cyrup's project-context section
/// (`cyrup-session/src/prompt/builder.rs`'s `project_context_text`).
const PROJECT_INSTRUCTIONS_OPEN: &str = "<project_instructions";
/// Closing tag of one context file (`project_context_text`).
const PROJECT_INSTRUCTIONS_CLOSE: &str = "</project_instructions>";

/// pi `GLOBAL_CONTEXT_FILE_NAMES` (`subagent-prompt-runtime.ts:121` @v0.68.0), compared
/// lower-cased — so it also covers cyrup's `AGENTS.MD`/`CLAUDE.MD` loader candidates.
const GLOBAL_CONTEXT_FILE_NAMES: [&str; 3] = ["agents.md", "agents.override.md", "claude.md"];

/// pi `expandContextPath` (`:131-138`): a leading `~` or `~/` resolves against `HOME`
/// (`USERPROFILE` on a host without one); anything else is taken verbatim.
fn expand_context_path(file_path: &str) -> PathBuf {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    if file_path == "~" {
        return home.map_or_else(|| PathBuf::from(file_path), PathBuf::from);
    }
    for prefix in ["~/", "~\\"] {
        if let Some(rest) = file_path.strip_prefix(prefix) {
            return home
                .map_or_else(|| PathBuf::from("~"), PathBuf::from)
                .join(rest);
        }
    }
    PathBuf::from(file_path)
}

/// pi `canonicalDirectory` (`:123-129`): `realpath`, else `path.resolve`.
fn canonical_directory(dir: &Path) -> PathBuf {
    cyrup_core::real_path::canonicalize(dir)
        .unwrap_or_else(|_| std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf()))
}

/// pi `isContextFilePath` (`:140-142`): the file's basename, lower-cased, is a context-file name.
fn is_context_file_path(file_path: &str) -> bool {
    expand_context_path(file_path)
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| GLOBAL_CONTEXT_FILE_NAMES.contains(&name.to_lowercase().as_str()))
}

/// pi `isGlobalContextFile` (`:144-148`): a context-file name whose directory IS the agent dir
/// (both canonicalized) — the file the child's own loader read as `ContextScope::Global`
/// (`cyrup-session/src/prompt/context_files.rs`).
fn is_global_context_file(file_path: &str, global_agent_dir: &Path) -> bool {
    if !is_context_file_path(file_path) {
        return false;
    }
    let expanded = expand_context_path(file_path);
    let Some(parent) = expanded.parent() else {
        return false;
    };
    canonical_directory(parent) == canonical_directory(global_agent_dir)
}

/// The `\s+path=(["'])(.*?)\1\s*>` tail of pi's `<project_instructions …>` pattern (`:151`),
/// matched against the text right after the tag name. Returns the path and how many bytes of
/// `after_tag` the header consumed (through its `>`). `.` does not cross a newline, and the
/// match is non-greedy: the FIRST closing quote followed by optional whitespace and `>` ends it.
fn parse_project_instructions_header(after_tag: &str) -> Option<(&str, usize)> {
    let lead = after_tag.len() - after_tag.trim_start().len();
    if lead == 0 {
        return None;
    }
    let after_path = after_tag.get(lead..)?.strip_prefix("path=")?;
    let quote = after_path.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let body = after_path.get(quote.len_utf8()..)?;
    let mut search = 0usize;
    loop {
        let quote_at = search.saturating_add(body.get(search..)?.find(quote)?);
        let candidate = body.get(..quote_at)?;
        if candidate.contains('\n') {
            return None;
        }
        let after_quote = body.get(quote_at.saturating_add(quote.len_utf8())..)?;
        let trimmed = after_quote.trim_start();
        if trimmed.starts_with('>') {
            let consumed = lead
                .saturating_add("path=".len())
                .saturating_add(quote.len_utf8())
                .saturating_add(quote_at)
                .saturating_add(quote.len_utf8())
                .saturating_add(after_quote.len() - trimmed.len())
                .saturating_add(1);
            return Some((candidate, consumed));
        }
        search = quote_at.saturating_add(quote.len_utf8());
    }
}

/// pi `stripGlobalInstructionsFromXmlContext` (`:150-153`): drop every
/// `<project_instructions path="…">…</project_instructions>` block (and the whitespace after it)
/// whose path is a global context file; every other block is kept byte-for-byte.
fn strip_global_instructions(section: &str, global_agent_dir: &Path) -> String {
    let mut out = String::with_capacity(section.len());
    let mut rest = section;
    while let Some(open_at) = rest.find(PROJECT_INSTRUCTIONS_OPEN) {
        let (Some(head), Some(from_open)) = (rest.get(..open_at), rest.get(open_at..)) else {
            break;
        };
        let after_tag = from_open
            .get(PROJECT_INSTRUCTIONS_OPEN.len()..)
            .unwrap_or("");
        let Some((path, header_len)) = parse_project_instructions_header(after_tag) else {
            // Not a block header (`<project_instructionsX`, no `path=`): keep the text, move on.
            out.push_str(head);
            out.push_str(PROJECT_INSTRUCTIONS_OPEN);
            rest = after_tag;
            continue;
        };
        let body_start = PROJECT_INSTRUCTIONS_OPEN.len().saturating_add(header_len);
        let Some(close_rel) = from_open
            .get(body_start..)
            .and_then(|body| body.find(PROJECT_INSTRUCTIONS_CLOSE))
        else {
            break;
        };
        let block_end = body_start
            .saturating_add(close_rel)
            .saturating_add(PROJECT_INSTRUCTIONS_CLOSE.len());
        // pi's pattern ends in `\s*`: the whitespace after the block belongs to it.
        let trailing = from_open.get(block_end..).unwrap_or("");
        let end = block_end.saturating_add(trailing.len() - trailing.trim_start().len());
        out.push_str(head);
        if !is_global_context_file(path, global_agent_dir) {
            out.push_str(from_open.get(..end).unwrap_or(""));
        }
        rest = from_open.get(end..).unwrap_or("");
    }
    out.push_str(rest);
    out
}

/// SUBA-101 — pi `stripGlobalContext` (`subagent-prompt-runtime.ts:171-181` @v0.68.0), on cyrup's
/// delimiters: inside every `<project_context>…</project_context>` section, remove the context
/// files the child's loader read from the GLOBAL agent dir (`global_agent_dir`, pi
/// `getAgentDir()`), keeping every ancestor/cwd file; a section left with no file at all is
/// removed whole, exactly as [`strip_project_context`] removes it.
///
/// `[CYRUP-DELTA]` — upstream also rewrites pi's legacy `# Project Context` markdown header form
/// (`stripGlobalInstructionsFromLegacyContext`); cyrup's prompt builder has only ever emitted the
/// XML form, so there is no legacy section to rewrite (the same reason [`strip_project_context`]
/// handles only the XML delimiters). Tag matching is case-sensitive for the same reason: cyrup's
/// emitter writes one fixed spelling.
#[must_use]
pub fn strip_global_context(prompt: &str, global_agent_dir: &Path) -> String {
    let mut out = String::with_capacity(prompt.len());
    let mut cursor = 0usize;
    while let Some(open_rel) = prompt
        .get(cursor..)
        .and_then(|r| r.find(PROJECT_CONTEXT_OPEN))
    {
        let start = cursor.saturating_add(open_rel);
        let Some(close_rel) = prompt
            .get(start..)
            .and_then(|r| r.find(PROJECT_CONTEXT_CLOSE))
        else {
            break;
        };
        let end = start
            .saturating_add(close_rel)
            .saturating_add(PROJECT_CONTEXT_CLOSE.len());
        let head = prompt.get(cursor..start).unwrap_or("");
        let section = prompt.get(start..end).unwrap_or("");
        let rewritten = strip_global_instructions(section, global_agent_dir);
        if rewritten.contains(PROJECT_INSTRUCTIONS_OPEN) {
            out.push_str(head);
            out.push_str(&rewritten);
        } else {
            // Nothing inherited is left: drop the whole section and the blank line the assembler
            // put before it, as `strip_delimited_section` does for `strip_project_context`.
            out.push_str(head.trim_end_matches(['\n', '\r', ' ', '\t']));
        }
        cursor = end;
    }
    out.push_str(prompt.get(cursor..).unwrap_or(""));
    out
}

/// The orchestration skill's name, as it appears inside a `<name>` element of cyrup's
/// `<available_skills>` block. Deliberately the SAME constant
/// [`crate::discovery::skills::SUBAGENT_ORCHESTRATION_SKILL`] carries — one name, two enforcement
/// points (that module refuses to RESOLVE it for a child; this one removes it from a prompt the
/// child INHERITED), and they must never drift.
const SUBAGENT_ORCHESTRATION_SKILL: &str = crate::discovery::skills::SUBAGENT_ORCHESTRATION_SKILL;

/// pi `stripSubagentOrchestrationSkill` (`subagent-prompt-runtime.ts:159-163`): remove the
/// `pi-subagents` entry from an inherited `<available_skills>` block, leaving every other skill in
/// place.
///
/// Ports upstream's SECOND replace — the nested `<skill>…<name>pi-subagents</name>…</skill>` form,
/// which is the only shape cyrup's assembler emits (`skills_inject.rs:34-46`). Upstream's first
/// replace targets an attribute form (`<skill name="pi-subagents">`) cyrup never produces.
///
/// Unlike [`strip_inherited_skills`], this runs for EVERY child — including one that inherits
/// skills — because the orchestration skill is parent-only regardless of the inherit flag (pi calls
/// it unconditionally at `:108`, outside both `if` guards).
#[must_use]
pub fn strip_subagent_orchestration_skill(prompt: &str) -> String {
    let mut out = String::with_capacity(prompt.len());
    let mut rest = prompt;
    while let Some(open_at) = rest.find(SKILL_OPEN) {
        let Some(head) = rest.get(..open_at) else {
            break;
        };
        let Some(from_open) = rest.get(open_at..) else {
            break;
        };
        let Some(close_rel) = from_open.find(SKILL_CLOSE) else {
            // An unterminated `<skill>` is not a block; emit the remainder verbatim.
            break;
        };
        let end = close_rel.saturating_add(SKILL_CLOSE.len());
        let Some(block) = from_open.get(..end) else {
            break;
        };
        out.push_str(head);
        if !block_names_orchestration_skill(block) {
            out.push_str(block);
        } else {
            // Upstream's replacement is the empty string AND its pattern consumes the block's
            // trailing whitespace (`<\/skill>\s*`), so removing the entry leaves no blank line
            // where it used to be.
            rest = from_open.get(end..).unwrap_or("");
            let trimmed = rest.trim_start_matches([' ', '\t', '\r', '\n']);
            // Keep the indentation-free remainder, but never swallow the block's own closing
            // `</available_skills>` line separator entirely: re-emit a single newline so the
            // following element still starts on its own line.
            if !trimmed.is_empty() && rest.len() != trimmed.len() {
                out.push('\n');
            }
            rest = trimmed;
            continue;
        }
        rest = from_open.get(end..).unwrap_or("");
    }
    out.push_str(rest);
    out
}

/// Opening tag of one entry in cyrup's `<available_skills>` block (`skills_inject.rs:34`).
const SKILL_OPEN: &str = "<skill>";
/// Closing tag of one entry (`skills_inject.rs:46`).
const SKILL_CLOSE: &str = "</skill>";

/// pi `SUBAGENT_ORCHESTRATION_SKILL_NAME_PATTERN` (`:47`, `/<name>\s*pi-subagents\s*<\/name>/`):
/// does this `<skill>` block name the orchestration skill?
fn block_names_orchestration_skill(block: &str) -> bool {
    let mut rest = block;
    while let Some(at) = rest.find("<name>") {
        let Some(after) = rest.get(at.saturating_add("<name>".len())..) else {
            return false;
        };
        let Some(close) = after.find("</name>") else {
            return false;
        };
        if after.get(..close).unwrap_or("").trim() == SUBAGENT_ORCHESTRATION_SKILL {
            return true;
        }
        rest = after.get(close..).unwrap_or("");
    }
    false
}

/// pi `stripChildBoundaryInstructions` (`subagent-prompt-runtime.ts:165-171`): remove any boundary
/// block already present, then drop the leading blank lines that removal leaves.
///
/// Load-bearing for IDEMPOTENCE, not cosmetics: a child whose persona body was appended to a prompt
/// that already carried a boundary block (a fork, a resumed session, a re-entrant
/// `before_agent_start`) must end up with exactly ONE boundary block, and it must be the one this
/// run's flags select — not a stale `fanout` block from a run that was granted fanout.
fn strip_child_boundary_instructions(prompt: &str) -> String {
    let mut rewritten = prompt.to_string();
    for boundary in [
        CHILD_SUBAGENT_BOUNDARY_INSTRUCTIONS,
        CHILD_FANOUT_BOUNDARY_INSTRUCTIONS,
    ] {
        rewritten = rewritten.replace(boundary, "");
    }
    trim_leading_blank_lines(&rewritten).to_string()
}

/// pi's `.replace(/^(?:[ \t]*\r?\n)+/, "")` (`subagent-prompt-runtime.ts:170`): drop whole leading
/// BLANK lines only. A leading space on a non-blank first line is preserved, exactly as the regex
/// requires — the alternative (`trim_start`) would silently reflow an indented prompt body.
fn trim_leading_blank_lines(text: &str) -> &str {
    let mut rest = text;
    while let Some(line_end) = rest.find('\n') {
        let Some(first_line) = rest.get(..line_end) else {
            break;
        };
        if !first_line
            .chars()
            .all(|c| c == ' ' || c == '\t' || c == '\r')
        {
            break;
        }
        match rest.get(line_end.saturating_add(1)..) {
            Some(next) => rest = next,
            None => break,
        }
    }
    rest
}

/// pi `rewriteSubagentPrompt` (`subagent-prompt-runtime.ts:173-189`): strip what this child was told
/// not to inherit, remove any pre-existing boundary block, then PREFIX the boundary block this run
/// selects (plus the structured-output instruction when a schema was declared).
#[must_use]
pub fn rewrite_subagent_prompt(prompt: &str, opts: &PromptRewriteOptions) -> String {
    let mut rewritten = prompt.to_string();
    if !opts.inherit_project_context {
        rewritten = strip_project_context(&rewritten);
    }
    // SUBA-101 — pi `:212-214` @v0.68.0: independent of the project flag above (after a full
    // project strip there is no section left, so this is then a no-op).
    if !opts.inherit_global_context {
        let global_agent_dir = opts
            .global_agent_dir
            .clone()
            .unwrap_or_else(crate::paths::agent_dir);
        rewritten = strip_global_context(&rewritten, &global_agent_dir);
    }
    if !opts.inherit_skills {
        rewritten = strip_inherited_skills(&rewritten);
    }
    // pi `:108` — UNCONDITIONAL, outside both `if` guards above: even a child that inherits every
    // other skill must not inherit the parent's orchestration skill.
    rewritten = strip_subagent_orchestration_skill(&rewritten);
    rewritten = strip_child_boundary_instructions(&rewritten);
    let boundary = if opts.fanout_child {
        CHILD_FANOUT_BOUNDARY_INSTRUCTIONS
    } else {
        CHILD_SUBAGENT_BOUNDARY_INSTRUCTIONS
    };
    let structured = if opts.structured_output {
        format!("\n\n{STRUCTURED_OUTPUT_INSTRUCTION}")
    } else {
        String::new()
    };
    format!("{boundary}{structured}\n\n{rewritten}")
}

/// pi `isParentOnlySubagentMessage` (`:115-120`): a `custom` message whose type is parent-only.
fn is_parent_only_custom(message: &AgentMessage) -> bool {
    match message {
        AgentMessage::Custom { kind, .. } => {
            PARENT_ONLY_CUSTOM_MESSAGE_TYPES.contains(&kind.as_str())
        }
        _ => false,
    }
}

/// pi `stripParentOnlySubagentMessages` (`subagent-prompt-runtime.ts:249-269`): drop the parent's
/// orchestration bookkeeping from the context a CHILD sends to the model.
///
/// Returns `None` when nothing changed, so the caller can leave the in-flight list untouched
/// (pi's `if (messages === event.messages) return undefined;`, `:319`) rather than handing back an
/// identical copy the dispatcher would treat as a mutation.
///
/// `preserve_fanout_tool_history` is pi's `SUBAGENT_FANOUT_CHILD_ENV === "1"` check (`:142`): a
/// child that IS authorized to fan out keeps its own `subagent` calls and results, because for it
/// they are its own work rather than the parent's. A plain child keeps neither.
#[must_use]
pub fn strip_parent_only_subagent_messages(
    messages: &[Arc<AgentMessage>],
    preserve_fanout_tool_history: bool,
) -> Option<Vec<Arc<AgentMessage>>> {
    let mut changed = false;
    let mut filtered: Vec<Arc<AgentMessage>> = Vec::with_capacity(messages.len());
    for message in messages {
        let drop_subagent_tool_result = !preserve_fanout_tool_history
            && matches!(message.as_ref(), AgentMessage::ToolResult(tr) if tr.tool_name == SUBAGENT_TOOL_NAME);
        if is_parent_only_custom(message) || drop_subagent_tool_result {
            changed = true;
            continue;
        }
        if preserve_fanout_tool_history {
            filtered.push(Arc::clone(message));
            continue;
        }
        match strip_assistant_subagent_tool_calls(message) {
            // pi returns `undefined` for an assistant message left with NO content at all — the
            // message existed only to make the call, so it is dropped rather than sent empty.
            None => changed = true,
            Some(stripped) => {
                if !Arc::ptr_eq(&stripped, message) {
                    changed = true;
                }
                filtered.push(stripped);
            }
        }
    }
    changed.then_some(filtered)
}

/// pi `stripAssistantSubagentToolCallBlocks` (`:132-139`): remove `subagent` tool-call blocks from
/// an assistant message; `None` means the message became empty and must be dropped entirely.
/// Any non-assistant message passes through untouched.
/// Returns the SAME handle when nothing was stripped, so the caller's `Arc::ptr_eq` check is an
/// exact "was this message rewritten?" test and an untouched message is never re-allocated.
fn strip_assistant_subagent_tool_calls(message: &Arc<AgentMessage>) -> Option<Arc<AgentMessage>> {
    let AgentMessage::Assistant(assistant) = message.as_ref() else {
        return Some(Arc::clone(message));
    };
    let kept: Vec<Content> = assistant
        .content
        .iter()
        .filter(|block| !matches!(block, Content::ToolCall(tc) if tc.name == SUBAGENT_TOOL_NAME))
        .cloned()
        .collect();
    if kept.len() == assistant.content.len() {
        return Some(Arc::clone(message));
    }
    if kept.is_empty() {
        return None;
    }
    let mut assistant = (**assistant).clone();
    assistant.content = kept;
    Some(Arc::new(AgentMessage::Assistant(Arc::new(assistant))))
}

/// The JSON Pointer the caller's whole schema is relocated to once nested under the wrapper's
/// `value` property (pi `createStructuredOutputToolParameters`, `structured-output.ts:65`).
const STRUCTURED_OUTPUT_VALUE_POINTER: &str = "#/properties/value";

/// Keywords whose value is a MAP of name → subschema (pi `SCHEMA_MAP_KEYWORDS`,
/// `structured-output.ts:19`).
const SCHEMA_MAP_KEYWORDS: &[&str] = &[
    "properties",
    "patternProperties",
    "$defs",
    "definitions",
    "dependentSchemas",
];

/// Keywords whose value is a SINGLE subschema (pi `SCHEMA_SINGLE_KEYWORDS`, `:20`).
const SCHEMA_SINGLE_KEYWORDS: &[&str] = &[
    "additionalItems",
    "additionalProperties",
    "contains",
    "not",
    "propertyNames",
    "if",
    "then",
    "else",
    "unevaluatedItems",
    "unevaluatedProperties",
    "contentSchema",
];

/// Keywords whose value is an ARRAY of subschemas (pi `SCHEMA_ARRAY_KEYWORDS`, `:21`).
const SCHEMA_ARRAY_KEYWORDS: &[&str] = &["allOf", "anyOf", "oneOf", "prefixItems"];

/// pi `rewriteLocalJsonPointerRefs` (`structured-output.ts:23-60`).
///
/// Nesting the caller's `outputSchema` under the tool parameters' `value` property MOVES every
/// node in it one resource-relative level deeper, which silently invalidates every local JSON
/// Pointer inside it: a schema that says `{"$defs":{"Node":…},"$ref":"#/$defs/Node"}` becomes a
/// tool schema whose `#/$defs/Node` resolves against the WRAPPER — where no `$defs` exists. The
/// model is then handed a schema it cannot satisfy (and a strict validator rejects the whole tool
/// definition). Rewriting `#` → `#/properties/value` and `#/x` → `#/properties/value/x` restores
/// every pointer.
///
/// `inherits_wrapper_resource` implements pi's `sharesWrapperResource` guard: a subschema that
/// declares its own `$id` starts a NEW JSON Schema resource, so its `#`-relative pointers resolve
/// against itself, not the wrapper — neither it nor anything beneath it is rewritten.
fn rewrite_local_json_pointer_refs(
    schema: &serde_json::Value,
    pointer_prefix: &str,
    inherits_wrapper_resource: bool,
) -> serde_json::Value {
    // pi `:24`: booleans, `null`, scalars and arrays pass through untouched.
    let serde_json::Value::Object(source) = schema else {
        return schema.clone();
    };
    let mut rewritten = source.clone();
    let shares_wrapper_resource =
        inherits_wrapper_resource && !source.get("$id").is_some_and(serde_json::Value::is_string);

    if shares_wrapper_resource {
        for keyword in ["$ref", "$dynamicRef", "$recursiveRef"] {
            let Some(serde_json::Value::String(reference)) = source.get(keyword) else {
                continue;
            };
            if reference == "#" {
                rewritten.insert(keyword.to_string(), pointer_prefix.into());
            } else if let Some(rest) = reference.strip_prefix('#')
                && rest.starts_with('/')
            {
                rewritten.insert(
                    keyword.to_string(),
                    format!("{pointer_prefix}{rest}").into(),
                );
            }
        }
    }

    let recurse = |nested: &serde_json::Value| {
        rewrite_local_json_pointer_refs(nested, pointer_prefix, shares_wrapper_resource)
    };

    for keyword in SCHEMA_MAP_KEYWORDS {
        let Some(serde_json::Value::Object(entries)) = source.get(*keyword) else {
            continue;
        };
        let mapped: serde_json::Map<String, serde_json::Value> = entries
            .iter()
            .map(|(name, nested)| (name.clone(), recurse(nested)))
            .collect();
        rewritten.insert((*keyword).to_string(), serde_json::Value::Object(mapped));
    }

    // `items` is either a tuple (draft-07 array form) or a single subschema (pi `:43-45`).
    match source.get("items") {
        Some(serde_json::Value::Array(items)) => {
            rewritten.insert(
                "items".to_string(),
                serde_json::Value::Array(items.iter().map(&recurse).collect()),
            );
        }
        Some(single) => {
            rewritten.insert("items".to_string(), recurse(single));
        }
        None => {}
    }

    for keyword in SCHEMA_SINGLE_KEYWORDS {
        if let Some(nested) = source.get(*keyword) {
            rewritten.insert((*keyword).to_string(), recurse(nested));
        }
    }

    for keyword in SCHEMA_ARRAY_KEYWORDS {
        if let Some(serde_json::Value::Array(items)) = source.get(*keyword) {
            rewritten.insert(
                (*keyword).to_string(),
                serde_json::Value::Array(items.iter().map(&recurse).collect()),
            );
        }
    }

    // Draft-07 `dependencies` is a union: a property-name ARRAY is data, not a schema (pi `:52-58`).
    if let Some(serde_json::Value::Object(dependencies)) = source.get("dependencies") {
        let mapped: serde_json::Map<String, serde_json::Value> = dependencies
            .iter()
            .map(|(name, nested)| {
                let value = if nested.is_array() {
                    nested.clone()
                } else {
                    recurse(nested)
                };
                (name.clone(), value)
            })
            .collect();
        rewritten.insert(
            "dependencies".to_string(),
            serde_json::Value::Object(mapped),
        );
    }

    serde_json::Value::Object(rewritten)
}

/// pi `createStructuredOutputToolParameters` (`structured-output.ts:62-69`): the caller's schema
/// nested under `value`, with every wrapper-relative JSON Pointer inside it rewritten.
#[must_use]
pub fn create_structured_output_tool_parameters(schema: &serde_json::Value) -> serde_json::Value {
    create_structured_output_tool_parameters_with(schema, None)
}

/// SUBA-105 — pi `createStructuredOutputToolParameters(schema, { acceptanceReport })`
/// (`structured-output.ts:64-74` @v0.68.0): with a report channel the parameters also carry
/// `acceptanceReport: { type: "object" }`, listed in `required` only for `report: "on"`.
#[must_use]
pub fn create_structured_output_tool_parameters_with(
    schema: &serde_json::Value,
    acceptance_report: Option<crate::exec::acceptance::model::AcceptanceReportMode>,
) -> serde_json::Value {
    use crate::exec::acceptance::model::AcceptanceReportMode;
    let acceptance_report = acceptance_report.filter(|mode| *mode != AcceptanceReportMode::Off);
    let mut properties = serde_json::Map::new();
    properties.insert(
        "value".to_string(),
        rewrite_local_json_pointer_refs(schema, STRUCTURED_OUTPUT_VALUE_POINTER, true),
    );
    if acceptance_report.is_some() {
        properties.insert(
            "acceptanceReport".to_string(),
            serde_json::json!({ "type": "object" }),
        );
    }
    let mut required = vec![serde_json::json!("value")];
    if acceptance_report == Some(AcceptanceReportMode::Required) {
        required.push(serde_json::json!("acceptanceReport"));
    }
    serde_json::json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

/// The child-side `structured_output` tool (pi `subagent-prompt-runtime.ts:288-313`).
pub struct StructuredOutputTool {
    /// The caller's declared JSON Schema, used to validate the submitted value.
    schema: serde_json::Value,
    /// `{ type: "object", properties: { value: <schema> }, required: ["value"],
    /// additionalProperties: false }` — pi builds the tool's parameters by NESTING the caller's
    /// schema under `value` rather than exposing it at the top level, so the model is constrained
    /// by the real schema instead of handed a freeform object. Built via
    /// [`create_structured_output_tool_parameters`], which also repoints the caller's local
    /// `$ref`s at their new depth; `schema` above stays the RAW schema, since validation of a
    /// submitted value resolves pointers against the caller's own root.
    parameters: serde_json::Value,
    /// Where the validated value is written for the parent to read back.
    output_path: PathBuf,
    /// SUBA-105 — the acceptance report channel (pi `structuredOutput.acceptanceReport` plus the
    /// file capture's `acceptanceReportPath`, `child-runtime-config.ts:41-43`,
    /// `structured-output.ts:203-214` @v0.68.0): where the call's `acceptanceReport` is written,
    /// and whether it is required. `None` is `report: "off"` — no `acceptanceReport` parameter.
    acceptance_report: Option<(
        PathBuf,
        crate::exec::acceptance::model::AcceptanceReportMode,
    )>,
}

impl StructuredOutputTool {
    /// Build the tool for `schema`, capturing to `output_path`.
    #[must_use]
    pub fn new(schema: serde_json::Value, output_path: PathBuf) -> Self {
        let parameters = create_structured_output_tool_parameters(&schema);
        Self {
            schema,
            parameters,
            output_path,
            acceptance_report: None,
        }
    }

    /// SUBA-105 — arm the `acceptanceReport` argument (builder-style): written to `path`, and
    /// required when `mode` is [`crate::exec::acceptance::model::AcceptanceReportMode::Required`].
    /// An `Off` mode leaves the tool without the parameter, exactly as no channel does.
    #[must_use]
    pub fn with_acceptance_report(
        mut self,
        path: PathBuf,
        mode: crate::exec::acceptance::model::AcceptanceReportMode,
    ) -> Self {
        if mode == crate::exec::acceptance::model::AcceptanceReportMode::Off {
            return self;
        }
        self.parameters = create_structured_output_tool_parameters_with(&self.schema, Some(mode));
        self.acceptance_report = Some((path, mode));
        self
    }
}

#[async_trait]
impl Tool for StructuredOutputTool {
    fn name(&self) -> &str {
        STRUCTURED_OUTPUT_TOOL_NAME
    }

    fn parameters(&self) -> &serde_json::Value {
        &self.parameters
    }

    fn description(&self) -> &str {
        STRUCTURED_OUTPUT_TOOL_DESCRIPTION
    }

    fn label(&self) -> Option<&str> {
        Some("Structured Output")
    }

    /// pi appends [`STRUCTURED_OUTPUT_INSTRUCTION`] to the CHILD's system prompt whenever the
    /// capture env var is set (`subagent-prompt-runtime.ts:111`). cyrup's extension API exposes no
    /// system-prompt append hook — `HostCtx::system_prompt` is read-only — but the `Tool` trait
    /// feeds exactly that section of the default system prompt via these two methods, so the
    /// instruction reaches the model by the idiomatic route instead of a bespoke one.
    ///
    /// This is also what finally makes [`crate::exec::structured::structured_output_instruction`] live: it was ported with
    /// pi's exact wording and then never called by anything.
    fn prompt_snippet(&self) -> Option<&str> {
        Some("structured_output: submit this step's required final structured result")
    }

    /// Per func-03 R-03-039 a guideline must NAME its tool so it stays meaningful once the tool is
    /// absent — pi's wording already does ("...calling the `structured_output` tool...").
    fn prompt_guidelines(&self) -> Vec<&str> {
        const GUIDELINES: &[&str] = &[STRUCTURED_OUTPUT_INSTRUCTION];
        GUIDELINES.to_vec()
    }

    /// Sequential, not [`ExecMode::Parallel`]: this call terminates the step and writes the single
    /// capture file the parent reads back, so it must not interleave with other tool calls.
    fn execution_mode(&self) -> ExecMode {
        ExecMode::Sequential
    }

    async fn execute(
        &self,
        _call_id: ToolCallId,
        params: serde_json::Value,
        _cancel: CancelToken,
        _on_update: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let value = params.get("value").cloned().ok_or_else(|| {
            ToolError::new("structured_output requires a `value` conforming to the declared schema")
        })?;

        // pi throws here (`subagent-prompt-runtime.ts:303-305`), which surfaces to the model as a
        // tool error it can retry — the capture file is deliberately NOT written on an invalid
        // value, so the parent's read-back still reports "missing" rather than reading a value
        // that never passed validation.
        validate_structured_output(&self.schema, &value).map_err(|message| {
            ToolError::new(format!("Structured output validation failed: {message}"))
        })?;

        // SUBA-105 — pi `registerStructuredOutputTool` (`subagent-prompt-runtime.ts:425-433`
        // @v0.68.0): with `report: "on"` a call that carries no `acceptanceReport` is refused, and
        // one whose report fails `validateAcceptanceReport` is refused with its errors — both as
        // retryable tool errors, with NOTHING captured, so the parent never reads a value whose
        // report was not accepted. An OPTIONAL report is captured unvalidated; the parent's
        // acceptance gate validates it (`evaluateAcceptance`, `acceptance.ts:1430-1436`).
        let report = params
            .get("acceptanceReport")
            .filter(|report| !report.is_null());
        if let Some((_, mode)) = &self.acceptance_report
            && *mode == crate::exec::acceptance::model::AcceptanceReportMode::Required
        {
            let Some(report) = report else {
                return Err(ToolError::new(
                    crate::exec::structured::MISSING_STRUCTURED_ACCEPTANCE_REPORT_ERROR,
                ));
            };
            let (validated, errors) =
                crate::exec::acceptance::model::report::validate::validate_acceptance_report(
                    report,
                    "acceptanceReport",
                );
            if validated.is_none() {
                return Err(ToolError::new(format!(
                    "Invalid structured output acceptance report: {}",
                    errors.join("; ")
                )));
            }
        }

        // pi `createStructuredOutputFileCapture` (`structured-output.ts:203-214` @v0.68.0): the
        // report is written BEFORE the value (whose presence is the parent's "the tool was called"
        // test), and a stale report from an earlier call is removed when this call carries none.
        if let Some((report_path, _)) = &self.acceptance_report {
            match report {
                Some(report) => {
                    write_private_json(report_path, report).map_err(|err| {
                        ToolError::new(format!("Failed to write structured output: {err}"))
                    })?;
                }
                None if report_path.exists() => {
                    std::fs::remove_file(report_path).map_err(|err| {
                        ToolError::new(format!("Failed to write structured output: {err}"))
                    })?;
                }
                None => {}
            }
        }

        if let Some(dir) = self.output_path.parent() {
            std::fs::create_dir_all(dir).map_err(|err| {
                ToolError::new(format!("Failed to write structured output: {err}"))
            })?;
        }
        let encoded = serde_json::to_vec(&value)
            .map_err(|err| ToolError::new(format!("Failed to encode structured output: {err}")))?;
        std::fs::write(&self.output_path, &encoded)
            .map_err(|err| ToolError::new(format!("Failed to write structured output: {err}")))?;

        // pi writes with `{ mode: 0o600 }`; the value can carry whatever the caller's schema
        // describes, so it gets the same owner-only treatment as the schema file itself.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&self.output_path, std::fs::Permissions::from_mode(0o600));
        }

        Ok(ToolResult {
            content: vec![Content::text("Structured output captured.")],
            details: Some(serde_json::json!({ "path": self.output_path.display().to_string() })),
            usage: None,
            added_tool_names: Vec::new(),
            // AGENT-045 — this tool writes the structured payload to `output_path` and reports the
            // path, so there is no in-band machine-readable half to carry. Declaring one here
            // would also require an `output_schema`, which this tool does not have.
            structured_content: None,
            // AGENT-046 — this is the SUCCESS path; a failure here returns `Err(ToolError)`.
            is_error: false,
            terminate: TerminateHint::Terminate,
        })
    }
}

/// SUBA-105 — write `value` as JSON to `path` with pi's `{ mode: 0o600 }`, creating the parent.
fn write_private_json(path: &std::path::Path, value: &serde_json::Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let encoded = serde_json::to_vec(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    std::fs::write(path, encoded)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// The child-side runtime extension: the optional `structured_output` tool, the
/// `before_agent_start` prompt rewrite, and the `context` history filter.
pub struct SubagentPromptRuntime {
    id: ExtensionId,
    /// `Some` only when this step declared an `outputSchema` (both structured env vars resolved).
    tool: Option<Arc<StructuredOutputTool>>,
    /// The NATIVE file-channel `contact_supervisor` — pi's `registerNativeSupervisorClient(pi)`
    /// (`subagent-prompt-runtime.ts:240`, added in `3ac0ef5`). `Some` only when this child has a
    /// resolvable supervisor channel AND `cyrup-intercom` will not be supplying its own
    /// broker-backed `contact_supervisor`
    /// ([`crate::native_supervisor::native_child_client_should_register`]) — cyrup's stand-in for
    /// upstream's `!hasTool(pi, "contact_supervisor")` guard, which `InitApi` cannot express.
    supervisor_tool: Option<Arc<crate::native_supervisor::NativeContactSupervisorTool>>,
    /// G106's SECOND child tool — the bare-named `intercom` fallback
    /// (`native-supervisor-channel.ts:305-321`). `Some` only when `contact_supervisor` also
    /// registers AND this agent's declared tool allowlist asked for `intercom`.
    intercom_fallback: Option<Arc<crate::native_supervisor::NativeChildIntercomTool>>,
    /// `None` reproduces pi's early return at `subagent-prompt-runtime.ts:333` — when NONE of the
    /// three child flags is defined the prompt is left exactly as assembled. In practice a real
    /// spawn always defines all three (`exec/mod.rs` writes both inherit flags and `child_role_env`
    /// writes the fanout flag), so this is the "not actually a subagent child" case.
    rewrite: Option<PromptRewriteOptions>,
    /// pi's `preserveCurrentFanoutToolHistory` (`:142`) — see
    /// [`strip_parent_only_subagent_messages`].
    preserve_fanout_tool_history: bool,
    /// pi's `registerToolBudget(pi, decodeToolBudgetEnv(process.env[TOOL_BUDGET_ENV]))`
    /// (`subagent-prompt-runtime.ts:263`). `Some` only when the parent shipped a budget in
    /// [`crate::exec::tool_budget::TOOL_BUDGET_ENV`]; `None` means every tool call passes
    /// untouched and this half of the runtime costs nothing.
    tool_budget: Option<ToolBudgetGuard>,
    /// G90 / pi `registerSteeringInbox` (`subagent-prompt-runtime.ts:328-470`). `Some` only when
    /// the parent handed this child a [`STEER_INBOX_ENV`] path — i.e. only for a child the parent
    /// gave a control root to: a background/async child (the async run dir) or, since WORKFLOW_14,
    /// a foreground WORKFLOW child (the workflow's own run dir). The child side has never had a
    /// foreground/background distinction and still has none — it reads three env vars and attaches
    /// a watcher — so widening the set of parents that supply them changed nothing here.
    steering: Option<Arc<SteeringInbox>>,
    /// pi `registerChildWatchdog(pi)` (`subagent-prompt-runtime.ts:477`). `Some` only when the
    /// parent armed this child through
    /// [`crate::watchdog::child_status::CHILD_WATCHDOG_CONFIG_ENV`] — the common case is `None`,
    /// since a child watchdog is off unless the orchestrator's own `subagents.watchdog.children`
    /// block turned it on. Owns its own [`crate::watchdog::runtime::MainWatchdogRuntime`], distinct
    /// from the orchestrator's ([`crate::extension::SubagentsExtension::watchdog`]).
    watchdog: Option<Arc<crate::watchdog::register_child::ChildWatchdog>>,
    /// The late-bound capability backend (`NativeExtension::set_host_services`), shared by the two
    /// halves of this runtime that need one at DELIVERY time rather than construction time: the
    /// child watchdog's warning sink, and SUBA-045's tool-availability diagnostic (which needs
    /// `all_tool_names()` — pi's `pi.getAllTools()` — at `agent_start`).
    ///
    /// `set_host_services` runs before `init`, but both consumers are built before BOTH (they have
    /// to be, to decide the subscription set), so each resolves through this slot when it fires.
    /// Shared with the closure handed to
    /// [`crate::watchdog::register_child::register_child_watchdog`].
    services: Arc<std::sync::Mutex<Option<Arc<dyn cyrup_ext::host::HostServices>>>>,
    /// pi `registerPermissionGate(pi)` (`subagent-prompt-runtime.ts:281-305,475`). `Some` only when
    /// the parent shipped a policy in
    /// [`crate::watchdog::permission_arbiter::PERMISSION_POLICY_ENV`] — upstream returns early on a
    /// missing policy (`:286`) and subscribes nothing.
    permission_gate: Option<PermissionGate>,
    /// SUBA-045 — pi's `refreshChildToolDiagnostic` inputs (`subagent-prompt-runtime.ts:98-103`).
    /// `Some` only when the parent wrote BOTH the diagnostic path and the required-tools list, which
    /// is the same gate upstream applies (`if (!filePath || !required) return undefined;`).
    tool_diagnostic: Option<ChildToolDiagnosticPlan>,
    /// SUBA-096 — pi `registerSubagentFastModeExtension` (`fast-mode-extension.ts:8-10` @v0.68.0):
    /// `true` only when the parent wrote [`FAST_MODE_ENV`]` = "1"`. Arms a `before_provider_request`
    /// handler that sets `service_tier: "priority"` on every outbound request body
    /// ([`rewrite_fast_mode_provider_request`]); `false` subscribes nothing, so a normal child pays
    /// nothing for it.
    fast_mode: bool,
    /// SUBA-063 — pi `registerRuntimeExtensionAcknowledgements` (`subagent-prompt-runtime.ts:116-140`
    /// @v0.64.0, `:68-93` @v0.68.0). `Some` only when the parent named an output file in
    /// [`crate::exec::runtime_acknowledged_extensions::RUNTIME_EXTENSION_ACK_PATH_ENV`] — which the
    /// parent does for every child it spawns — so a top-level process registers nothing.
    runtime_acknowledgements:
        Option<Arc<crate::exec::runtime_acknowledged_extensions::RuntimeExtensionAcknowledgements>>,
    /// SUBA-100 — a placed child's agent, skills, reads and memory as THIS machine resolved them
    /// (pi's bridge `configure`, `herdr-pi-bridge.ts:34-45,109-121` @v0.68.0). `Some` only in a
    /// child a Herdr placement launched ([`crate::placement::remote_resources::RESOURCES_ENV`]);
    /// its `before_agent_start` override replaces the launching side's prompt rewrite.
    placed_resources: Option<Arc<crate::placement::remote_resources::ResolvedRemoteResources>>,
    /// SUBA-134 — the child session's name and intercom route (pi
    /// `subagent-prompt-runtime.ts:532-550` @v0.71.0). `Some` when the parent handed this child a
    /// readable session name or an intercom routing name.
    session_identity: Option<Arc<ChildSessionIdentity>>,
    /// SUBA-232 — pi `registerWaitTool(pi, waitState, …, { nestedRootRunId })`
    /// (`subagent-prompt-runtime.ts:520` @ad11b7ab): the child's own `bg_wait`. `Some` in every
    /// real subagent child ([`crate::spawn::nested_events::CHILD_ENV`] = `"1"`, which the parent
    /// writes on every spawn) and `None` in any other process, so a top-level session — whose
    /// `bg_wait` is the subagents extension's — can never be handed a second one.
    wait_tool: Option<Arc<crate::extension::wait_tool::WaitTool>>,
    /// The user-input set [`Self::wait_tool`]'s calls register in, fed from this runtime's `input`
    /// subscription — upstream's `wait-tool.ts:31-35` listener, which a child's `bg_wait` installs
    /// exactly as the root's does. `Some` exactly when `wait_tool` is.
    user_input_waits: Option<crate::background::wait::UserInputWaits>,
    /// The child wait's source, kept so every event can record the session's cwd on it
    /// ([`crate::extension::wait_tool::ChildWaitSource::observe_session_cwd`]). `Some` exactly when
    /// `wait_tool` is.
    wait_source: Option<crate::extension::wait_tool::ChildWaitSource>,
    /// SUBA-232 — the roots this child lists its own async runs under: its `bg_wait`'s and its
    /// `agent_end` drain's, one value so the two cannot disagree. `None` (a runtime assembled from
    /// parts) falls back to the process's own, [`crate::paths::Roots::from_env`].
    roots: Option<crate::paths::Roots>,
}

/// SUBA-134 — pi's `intercomSessionName` / `sessionName` pair and the `intercomIdClaimed` latch
/// (`subagent-prompt-runtime.ts:535-550` @v0.71.0).
///
/// cyrup-intercom asks at session start for this session's intercom id
/// ([`crate::tui::intercom::INTERCOM_SESSION_IDENTITY_EVENT`]); claiming the routing name there
/// frees the session name for the readable label. An intercom that never asks routes by name, so
/// the route stays the name.
#[derive(Debug)]
pub struct ChildSessionIdentity {
    /// pi `config.intercomSessionName` — the child's deterministic intercom target
    /// ([`crate::spawn::intercom_target::ENV_INTERCOM_SESSION_NAME`]).
    routing_name: Option<String>,
    /// pi `config.sessionName` — [`crate::exec::child_session_name::CHILD_SESSION_NAME_ENV`].
    session_name: Option<String>,
    /// pi `intercomIdClaimed`.
    claimed: std::sync::atomic::AtomicBool,
}

impl ChildSessionIdentity {
    /// Read both names from the child env; `None` when neither was handed down.
    #[must_use]
    pub fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let non_empty = |key: &str| {
            get(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let routing_name = non_empty(crate::spawn::intercom_target::ENV_INTERCOM_SESSION_NAME);
        let session_name = non_empty(crate::exec::child_session_name::CHILD_SESSION_NAME_ENV);
        (routing_name.is_some() || session_name.is_some()).then(|| Self {
            routing_name,
            session_name,
            claimed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// pi `:547`: `intercomIdClaimed ? config.sessionName || routingName : routingName ||
    /// config.sessionName`.
    #[must_use]
    pub fn name_to_apply(&self) -> Option<&str> {
        let (first, second) = if self.claimed.load(std::sync::atomic::Ordering::Acquire) {
            (&self.session_name, &self.routing_name)
        } else {
            (&self.routing_name, &self.session_name)
        };
        first.as_deref().or(second.as_deref())
    }
}

/// SUBA-096 — pi `rewriteFastModeProviderRequest` (`fast-mode-extension.ts:3-6` @v0.68.0): a JSON
/// object payload gains `service_tier: "priority"` with every other key untouched; anything else
/// (an array, a string, `null`) passes through unchanged, exactly as upstream returns
/// `event.payload` for a non-object.
#[must_use]
pub fn rewrite_fast_mode_provider_request(payload: &serde_json::Value) -> serde_json::Value {
    match payload {
        serde_json::Value::Object(map) => {
            let mut next = map.clone();
            next.insert(
                "service_tier".to_string(),
                serde_json::Value::String("priority".to_string()),
            );
            serde_json::Value::Object(next)
        }
        other => other.clone(),
    }
}

/// SUBA-045 — the child-side half of pi's `refreshChildToolDiagnostic`
/// (`subagent-prompt-runtime.ts:98-103`), resolved once from the environment at construction so the
/// `agent_start` handler is a registry read plus a diff.
#[derive(Clone, Debug)]
struct ChildToolDiagnosticPlan {
    /// `process.env[CHILD_TOOL_DIAGNOSTIC_PATH_ENV]`.
    path: PathBuf,
    /// `readRequiredChildTools()`.
    required: Vec<String>,
    /// `process.env[SUBAGENT_CHILD_AGENT_ENV]`, when the parent named the agent.
    agent: Option<String>,
    /// `readMcpDirectChildTools()`.
    mcp_direct_tools: Option<Vec<String>>,
}

/// pi `registerPermissionGate`'s closure state (`subagent-prompt-runtime.ts:281-305`): the decoded
/// policy, the audit path, the raw child-watchdog config the arbiter re-decodes for its model
/// selection, and the arbiter seam itself.
pub struct PermissionGate {
    policy: PermissionPolicy,
    raw_watchdog_config: Option<String>,
    audit_path: Option<PathBuf>,
    arbiter: Arc<dyn crate::watchdog::permission_arbiter::WatchdogPermissionAgent>,
    /// UW-5 / GAP-1 — `request.ctx`, which upstream's arbiter resolves its model against
    /// (`permission-arbiter.ts:96 @v0.68.0`). Resolved at ASK time, not at construction, because
    /// the capability backend is late-bound and the session model can change under a gate that
    /// outlives one model selection.
    ///
    /// Without it the arbiter has only `subagents.watchdog.children.model` to resolve from, which
    /// the default config leaves unset — so every `ask` denies with "the current Pi session model is
    /// unavailable" no matter which agent is bound. `None` is the embedder/test form.
    session: Option<crate::watchdog::review::WatchdogSessionContextFn>,
}

impl std::fmt::Debug for PermissionGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PermissionGate")
            .field("policy", &self.policy)
            .field("audit_path", &self.audit_path)
            .finish_non_exhaustive()
    }
}

/// What [`PERMISSION_POLICY_ENV`](crate::watchdog::permission_arbiter::PERMISSION_POLICY_ENV)
/// decoded to.
///
/// [CYRUP-DELTA] `Invalid` has no upstream shape: `decodePermissionRules` THROWS out of
/// `registerPermissionGate` and out of module init (`subagent-prompt-runtime.ts:285`), which kills
/// the child outright. That is fail-closed, and it must stay fail-closed here — treating an
/// undecodable policy as "no policy" would silently ungate every tool the parent meant to gate.
/// Blocking every tool call with the decode error is the same direction and strictly less severe
/// than killing the process, and it tells the operator what is wrong in the block reason.
#[derive(Debug, Clone)]
enum PermissionPolicy {
    Rules(crate::watchdog::permission_arbiter::PermissionRules),
    Invalid(String),
}

impl PermissionGate {
    /// pi's `tool_call` handler body (`subagent-prompt-runtime.ts:288-304`) — `Some(reason)` blocks
    /// the call, `None` lets it through.
    async fn evaluate(&self, tool_name: &str, input: &serde_json::Value) -> Option<String> {
        use crate::watchdog::permission_arbiter::{
            PermissionRuleDecision, WatchdogPermissionRequest, permission_decision,
            request_watchdog_permission,
        };
        let rules = match &self.policy {
            PermissionPolicy::Rules(rules) => rules,
            PermissionPolicy::Invalid(message) => {
                return Some(format!(
                    "Blocked by pi-subagents permission rule: the permission policy is invalid: \
                     {message}"
                ));
            }
        };
        match permission_decision(Some(rules), tool_name) {
            PermissionRuleDecision::Allow => None,
            PermissionRuleDecision::Deny => Some(format!(
                "Blocked by pi-subagents permission rule: '{tool_name}' is denied."
            )),
            PermissionRuleDecision::Ask => {
                let result = request_watchdog_permission(
                    &WatchdogPermissionRequest {
                        tool_name: tool_name.to_string(),
                        args: input.clone(),
                        raw_watchdog_config: self.raw_watchdog_config.clone(),
                        audit_path: self.audit_path.clone(),
                        // [CYRUP-DELTA] RESIDUAL, unchanged by UW-5: upstream races the turn
                        // against `request.signal` AND `ctx.signal`
                        // (`permission-arbiter.ts:139-140 @v0.68.0`). The cyrup `tool_call` hook
                        // carries neither — `HostEvent::ToolCall` has no token and `HostCtx` exposes
                        // none — so the arbiter's own `agentEndTimeoutMs` bound is the only thing
                        // that stops a hung turn here. That bound is real and fails closed, so the
                        // residual costs latency on an aborted child, never an approval.
                        cancel: None,
                        // `resolveWatchdogReviewModel(request.ctx, config)` (`:96 @v0.68.0`).
                        session: self.session.as_ref().and_then(|provider| provider()),
                    },
                    self.arbiter.as_ref(),
                )
                .await;
                (!result.approved)
                    .then(|| format!("Blocked by pi-subagents permission rule: {}", result.reason))
            }
        }
    }
}

/// The live counter behind a `toolBudget:` — pi's three `registerToolBudget` closure variables
/// (`toolCount`, `softNudged`, and the budget itself, `subagent-prompt-runtime.ts:306-325`).
///
/// `on_event` takes `&self`, so the mutable state lives behind a `Mutex` rather than in a JS
/// closure. A poisoned lock degrades to "do not block" — a budget is advisory scaffolding and must
/// never be the thing that kills a child run.
#[derive(Debug)]
struct ToolBudgetGuard {
    budget: crate::discovery::types::ResolvedToolBudget,
    state: std::sync::Mutex<ToolBudgetCounters>,
}

#[derive(Debug, Default)]
struct ToolBudgetCounters {
    tool_count: u32,
    soft_nudged: bool,
    /// The tool call whose RESULT should carry the one-time soft nudge — see
    /// [`SubagentPromptRuntime::on_event`]'s `[CYRUP-DELTA]` note on nudge delivery.
    pending_nudge: Option<(cyrup_core::ToolCallId, String)>,
}

impl SubagentPromptRuntime {
    /// The structured-output-only form (no prompt rewrite, no fanout grant).
    #[must_use]
    pub fn new(schema: serde_json::Value, output_path: PathBuf) -> Self {
        Self {
            id: ExtensionId::from(PROMPT_RUNTIME_EXTENSION_ID),
            tool: Some(Arc::new(StructuredOutputTool::new(schema, output_path))),
            supervisor_tool: None,
            intercom_fallback: None,
            rewrite: None,
            preserve_fanout_tool_history: false,
            tool_budget: None,
            steering: None,
            watchdog: None,
            services: Arc::new(std::sync::Mutex::new(None)),
            permission_gate: None,
            tool_diagnostic: None,
            fast_mode: false,
            runtime_acknowledgements: None,
            placed_resources: None,
            session_identity: None,
            wait_tool: None,
            user_input_waits: None,
            wait_source: None,
            roots: None,
        }
    }

    /// Build from already-resolved parts. Kept env-free so callers (and tests) construct the exact
    /// runtime under test without touching process-global environment state.
    #[must_use]
    pub fn from_parts(
        tool: Option<Arc<StructuredOutputTool>>,
        rewrite: Option<PromptRewriteOptions>,
        preserve_fanout_tool_history: bool,
    ) -> Self {
        Self {
            id: ExtensionId::from(PROMPT_RUNTIME_EXTENSION_ID),
            tool,
            supervisor_tool: None,
            intercom_fallback: None,
            rewrite,
            preserve_fanout_tool_history,
            tool_budget: None,
            steering: None,
            watchdog: None,
            services: Arc::new(std::sync::Mutex::new(None)),
            permission_gate: None,
            tool_diagnostic: None,
            fast_mode: false,
            runtime_acknowledgements: None,
            placed_resources: None,
            session_identity: None,
            wait_tool: None,
            user_input_waits: None,
            wait_source: None,
            roots: None,
        }
    }

    /// SUBA-100 — arm the placed child's remote-resource override (see the `placed_resources`
    /// field doc).
    #[must_use]
    pub fn with_placed_resources(
        mut self,
        resolved: Option<crate::placement::remote_resources::ResolvedRemoteResources>,
    ) -> Self {
        self.placed_resources = resolved.map(Arc::new);
        self
    }

    /// SUBA-096 — arm the fast-mode request rewrite (see the `fast_mode` field doc).
    #[must_use]
    pub fn with_fast_mode(mut self, fast_mode: bool) -> Self {
        self.fast_mode = fast_mode;
        self
    }

    /// SUBA-134 — arm the child's session naming and intercom route claim (see the
    /// `session_identity` field doc).
    #[must_use]
    pub fn with_session_identity(mut self, identity: Option<ChildSessionIdentity>) -> Self {
        self.session_identity = identity.map(Arc::new);
        self
    }

    /// SUBA-063 — arm the runtime-extension acknowledgement collector from the child's env (pi
    /// `const outputPath = process.env[RUNTIME_EXTENSION_ACK_PATH_ENV]?.trim(); if (!outputPath)
    /// return;`, `subagent-prompt-runtime.ts:117-118` @v0.64.0).
    #[must_use]
    pub fn with_runtime_acknowledgements(mut self, get: &dyn Fn(&str) -> Option<String>) -> Self {
        self.runtime_acknowledgements =
            crate::exec::runtime_acknowledged_extensions::RuntimeExtensionAcknowledgements::from_env(
                get,
            )
            .map(Arc::new);
        self
    }

    /// Attach the child-side steering inbox (pi `registerSteeringInbox`,
    /// `subagent-prompt-runtime.ts:328-585`). `None` leaves the child with no live steering channel,
    /// which is every foreground child.
    ///
    /// The request-only form. SUBA-049's return path (capability + acknowledgments) is opt-in
    /// through [`Self::with_steering_channel`], because upstream itself treats
    /// `SUBAGENT_STEER_ACK_DIR_ENV` / `SUBAGENT_STEER_CAPABILITY_ENV` as independently optional
    /// (`subagent-prompt-runtime.ts:334-335`, each guarded on its own): a child handed only an
    /// inbox still delivers, it just does not report.
    #[must_use]
    pub fn with_steering_inbox(self, dir: Option<PathBuf>) -> Self {
        self.with_steering_channel(dir, None, None, 0)
    }

    /// SUBA-049 — the full child-side steering channel: the request inbox, the acknowledgment
    /// directory, the capability file, and this child's flat index (which every record carries so a
    /// fan-out's parent can tell which child answered).
    #[must_use]
    pub fn with_steering_channel(
        mut self,
        dir: Option<PathBuf>,
        ack_dir: Option<PathBuf>,
        capability_path: Option<PathBuf>,
        child_index: usize,
    ) -> Self {
        self.steering = dir.map(|dir| {
            Arc::new(SteeringInbox::new(
                dir,
                ack_dir,
                capability_path,
                child_index,
            ))
        });
        self
    }

    /// The steering inbox this runtime watches, if any — exposed so a test can drive the real
    /// lifecycle instead of reaching into private state.
    #[must_use]
    pub fn steering_inbox(&self) -> Option<&Arc<SteeringInbox>> {
        self.steering.as_ref()
    }

    /// Attach the NATIVE file-channel `contact_supervisor` (pi `registerNativeSupervisorClient`,
    /// `subagent-prompt-runtime.ts:240`).
    #[must_use]
    pub fn with_supervisor_tool(
        mut self,
        tool: Option<Arc<crate::native_supervisor::NativeContactSupervisorTool>>,
    ) -> Self {
        self.supervisor_tool = tool;
        self
    }

    /// Attach G106's child-side `intercom` fallback (pi
    /// `registerNativeSupervisorClient(pi)` with `includeIntercomFallback` left on,
    /// `subagent-prompt-runtime.ts:275-277`).
    #[must_use]
    pub fn with_intercom_fallback(
        mut self,
        tool: Option<Arc<crate::native_supervisor::NativeChildIntercomTool>>,
    ) -> Self {
        self.intercom_fallback = tool;
        self
    }

    /// Attach the CHILD watchdog (pi `registerChildWatchdog(pi)`,
    /// `subagent-prompt-runtime.ts:477`). `None` — the common case — leaves the child unwatched.
    #[must_use]
    pub fn with_watchdog(
        mut self,
        watchdog: Option<Arc<crate::watchdog::register_child::ChildWatchdog>>,
        services: Arc<std::sync::Mutex<Option<Arc<dyn cyrup_ext::host::HostServices>>>>,
    ) -> Self {
        self.watchdog = watchdog;
        self.services = services;
        self
    }

    /// SUBA-232 — attach the child's `bg_wait` and the user-input set its calls register in (the
    /// set this runtime's `input` handler ends). `None` registers no wait.
    #[must_use]
    pub fn with_wait_tool(mut self, wait: Option<ChildWait>) -> Self {
        if let Some(wait) = wait {
            self.wait_tool = Some(wait.tool);
            self.user_input_waits = Some(wait.waits);
            self.wait_source = Some(wait.source);
        } else {
            self.wait_tool = None;
            self.user_input_waits = None;
            self.wait_source = None;
        }
        self
    }

    /// SUBA-232 — the roots this child's `bg_wait` and `agent_end` drain list under.
    #[must_use]
    pub fn with_roots(mut self, roots: crate::paths::Roots) -> Self {
        self.roots = Some(roots);
        self
    }

    /// SUBA-045 — arm the tool-availability diagnostic from the parent's two env vars (pi
    /// `refreshChildToolDiagnostic`'s `filePath`/`required` pair, `subagent-prompt-runtime.ts:99-101`).
    ///
    /// Both must be present, which is upstream's `if (!filePath || !required) return undefined;`:
    /// the parent writes them together (`pi-args.ts:610-616`) or not at all, so one without the
    /// other is not a configuration to interpret.
    #[must_use]
    pub fn with_tool_diagnostic(mut self, get: &dyn Fn(&str) -> Option<String>) -> Self {
        use crate::exec::tool_availability as ta;
        let path = get(ta::CHILD_TOOL_DIAGNOSTIC_PATH_ENV)
            .map(|raw| raw.trim().to_string())
            .filter(|raw| !raw.is_empty());
        let required = crate::native_supervisor::read_required_child_tools(get);
        if let (Some(path), Some(required)) = (path, required) {
            self.tool_diagnostic = Some(ChildToolDiagnosticPlan {
                path: PathBuf::from(path),
                required,
                agent: get(crate::spawn::intercom_target::ENV_CHILD_AGENT)
                    .map(|raw| raw.trim().to_string())
                    .filter(|raw| !raw.is_empty()),
                mcp_direct_tools: ta::read_mcp_direct_child_tools(get),
            });
        }
        self
    }

    /// SUBA-045 — pi's `agent_start` tool check (`subagent-prompt-runtime.ts:496-501` @v0.71.0):
    /// diff the required list against the child's REAL registry, record the diagnostic, and REFUSE
    /// the run when anything is missing.
    ///
    /// Upstream's handler `throw new Error(formatChildToolDiagnostic(diagnostic))` (#1356, v0.55.0),
    /// and its foreground parent aborts the child the moment `agent_start` carries a diagnostic
    /// (`foreground/execution.ts:982-993`). cyrup's child is its own process, so the refusal happens
    /// here, in the child: [`ControlOp::Abort`](cyrup_ext::host::ControlOp::Abort) stops the run this
    /// `agent_start` opened, before its first model call, and the parent reports the file's text as
    /// the run's error (`attempt_runner::diagnose_attempt_error`, which ranks it above the aborted
    /// assistant message). This check is the ONLY guard on a child's real tool menu now that the
    /// parent no longer predicts it (SUBA-114).
    ///
    /// The available list is `pi.getAllTools().map((tool) => tool.name)`, which is
    /// [`cyrup_ext::host::HostServices::all_tool_names`]. A backend that cannot answer is treated as
    /// "no snapshot", and the refresh is SKIPPED rather than run against an empty registry — an
    /// empty answer would report every required tool as missing, which is the loudest possible way
    /// to be wrong. (Upstream cannot reach this state: `pi.getAllTools()` is synchronous and always
    /// present.)
    fn refresh_tool_diagnostic(&self) {
        let Some(plan) = &self.tool_diagnostic else {
            return;
        };
        let services = self
            .services
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(services) = services else {
            return;
        };
        let Some(available) = services.all_tool_names() else {
            return;
        };
        let Some(diagnostic) = crate::exec::tool_availability::write_child_tool_diagnostic(
            &plan.path,
            &plan.required,
            &available,
            plan.agent.as_deref(),
            plan.mcp_direct_tools.as_deref(),
        ) else {
            return;
        };
        // Upstream's thrown message, in the child's own log — the parent's copy comes from the
        // file, but a child run by hand (or whose parent died) still says why it stopped.
        let message = crate::exec::tool_availability::format_child_tool_diagnostic(&diagnostic);
        tracing::warn!(%message, "subagent child refused at agent_start: required tools missing");
        if let Err(err) = services.control(cyrup_ext::host::ControlOp::Abort) {
            tracing::warn!(%err, "subagent child tool check could not abort its run");
        }
    }

    /// The child watchdog this runtime drives, if any — exposed so a test can drive the real
    /// lifecycle instead of reaching into private state.
    #[must_use]
    pub fn watchdog(&self) -> Option<&Arc<crate::watchdog::register_child::ChildWatchdog>> {
        self.watchdog.as_ref()
    }

    /// SUBA-232 — the user-input set this child's `bg_wait` calls register in, exposed (like
    /// [`Self::watchdog`]) so a test can see a wait open and watch the `input` edge end it.
    #[must_use]
    pub fn child_user_input_waits(&self) -> Option<&crate::background::wait::UserInputWaits> {
        self.user_input_waits.as_ref()
    }

    /// Attach the child-side permission gate (pi `registerPermissionGate`,
    /// `subagent-prompt-runtime.ts:281-305`, called at `:475`).
    ///
    /// `raw_watchdog_config` is [`crate::watchdog::child_status::CHILD_WATCHDOG_CONFIG_ENV`]'s raw
    /// value, forwarded verbatim because the arbiter re-decodes it for its own model selection
    /// (`permission-arbiter.ts:63,86`) — an `ask` in a child whose watchdog is off has no reviewer
    /// and therefore denies.
    #[must_use]
    ///
    /// `session` is upstream's `request.ctx` (`permission-arbiter.ts:96 @v0.68.0`) as a LATE-bound
    /// getter — see [`PermissionGate::session`] for why passing `None` here produces an arbiter
    /// that can never approve in the default configuration.
    pub fn with_permission_gate(
        mut self,
        encoded_policy: Option<&str>,
        raw_watchdog_config: Option<String>,
        audit_path: Option<PathBuf>,
        arbiter: Arc<dyn crate::watchdog::permission_arbiter::WatchdogPermissionAgent>,
        session: Option<crate::watchdog::review::WatchdogSessionContextFn>,
    ) -> Self {
        // pi `:285-286`: `const rules = decodePermissionRules(...); if (!rules) return;` — no
        // policy means no handler at all.
        self.permission_gate =
            match crate::watchdog::permission_arbiter::decode_permission_rules(encoded_policy) {
                Ok(None) => None,
                Ok(Some(rules)) => Some(PermissionGate {
                    policy: PermissionPolicy::Rules(rules),
                    raw_watchdog_config,
                    audit_path,
                    arbiter,
                    session,
                }),
                Err(message) => Some(PermissionGate {
                    policy: PermissionPolicy::Invalid(message),
                    raw_watchdog_config,
                    audit_path,
                    arbiter,
                    session,
                }),
            };
        self
    }

    /// The permission gate this runtime enforces, if any — exposed so a test drives the real
    /// dispatch rather than reaching into private state.
    #[must_use]
    pub fn permission_gate(&self) -> Option<&PermissionGate> {
        self.permission_gate.as_ref()
    }

    /// Whether every half of this runtime is unarmed, i.e. registering it would install nothing.
    /// [`prompt_runtime_extension_from`] returns `None` in that case, which is upstream's "not
    /// actually a subagent child" state.
    #[must_use]
    pub fn is_inert(&self) -> bool {
        self.tool.is_none()
            && self.rewrite.is_none()
            && self.supervisor_tool.is_none()
            && self.intercom_fallback.is_none()
            && self.tool_budget.is_none()
            && self.steering.is_none()
            && self.watchdog.is_none()
            && self.permission_gate.is_none()
            // SUBA-045: a child armed with ONLY the tool-availability diagnostic is not inert — it
            // has a real `agent_start` job. Upstream never faces the question (it loads the runtime
            // into every child unconditionally); cyrup's `is_inert` gate is the cyrup-side stand-in
            // for that, so every half that does work has to be named here.
            && self.tool_diagnostic.is_none()
            // SUBA-096: a child whose only job is the fast-mode rewrite still has a real job.
            && !self.fast_mode
            // SUBA-063: a child asked to report its acknowledged extensions has a real job too.
            && self.runtime_acknowledgements.is_none()
            // SUBA-100: a placed child's remote agent prompt and tools are its whole persona.
            && self.placed_resources.is_none()
            // SUBA-134: naming the child's own session is a real job.
            && self.session_identity.is_none()
            // SUBA-232: a child's `bg_wait` is a real job — and since every real child carries
            // one, no real child is inert any more, which is upstream's own shape (it loads the
            // runtime into every child unconditionally).
            && self.wait_tool.is_none()
    }

    /// Attach the parent-supplied tool budget (pi `registerToolBudget`,
    /// `subagent-prompt-runtime.ts:306-325`). `None` leaves every tool call untouched.
    #[must_use]
    pub fn with_tool_budget(
        mut self,
        budget: Option<crate::discovery::types::ResolvedToolBudget>,
    ) -> Self {
        self.tool_budget = budget.map(|budget| ToolBudgetGuard {
            budget,
            state: std::sync::Mutex::new(ToolBudgetCounters::default()),
        });
        self
    }
}

#[async_trait]
impl NativeExtension for SubagentPromptRuntime {
    fn id(&self) -> ExtensionId {
        self.id.clone()
    }

    /// Ambient (SEAM-071/SEAM-074): the prompt runtime ships inside upstream's installed
    /// pi-subagents package, so it lives in the PATH tier `noExtensions` collapses
    /// (`resource-loader.ts:451-453` @v0.83.0) and is re-injected by path in a subagent child
    /// (`pi-subagents/src/runs/shared/pi-args.ts:413-417` @v0.47.1).
    fn is_ambient(&self) -> bool {
        true
    }

    /// Registers the tool when one exists and declares the two mutating seams pi's runtime hooks
    /// (`onRuntimeEvent("context", …)` `:317` and `onRuntimeEvent("before_agent_start", …)` `:323`).
    ///
    /// The subscription is not decoration: `Dispatcher::no_subscribers` short-circuits an event
    /// with no declared listener, so an unsubscribed handler is never called at all.
    async fn init(&self, api: &mut InitApi) -> Result<(), ExtError> {
        if let Some(tool) = &self.tool {
            api.register_tool(tool.clone());
        }
        // pi `registerSubagentPromptRuntime` calls `registerNativeSupervisorClient(pi)`
        // unconditionally (`subagent-prompt-runtime.ts:240`); the decision of whether a tool is
        // actually produced lives in the resolver below, exactly as upstream's own
        // `if (!readChildMetadata()) return;` early return does.
        if let Some(tool) = &self.supervisor_tool {
            api.register_tool(tool.clone());
        }
        // The fallback is registered AFTER `contact_supervisor`, matching upstream's own ordering
        // (`registerNativeSupervisorFallbackOnce` calls `registerNativeSupervisorClientOnce`
        // first): the primary tool must exist before a tool whose description tells the model to
        // "prefer contact_supervisor when available" is offered.
        if let Some(tool) = &self.intercom_fallback {
            api.register_tool(tool.clone());
        }
        // SUBA-232 — pi `subagent-prompt-runtime.ts:520` @ad11b7ab, `registerWaitTool(…)` in every
        // child. This runtime is the ONLY place a child registers it: the fan-out child's
        // `ChildSafe` subagents arm deliberately does not (see `WaitTool`'s doc).
        if let Some(tool) = &self.wait_tool {
            api.register_tool(tool.clone());
        }
        // `context` is subscribed unconditionally, exactly as pi registers its handler
        // unconditionally: this extension exists ONLY inside a subagent child, and every subagent
        // child must have the parent's orchestration bookkeeping filtered out of its context.
        let mut kinds = vec![EventKind::Context];
        if self.rewrite.is_some()
            || self.placed_resources.is_some()
            || self.session_identity.is_some()
        {
            kinds.push(EventKind::BeforeAgentStart);
        }
        // SUBA-134 — pi `pi.events.on(INTERCOM_SESSION_IDENTITY_EVENT, …)`, registered only when
        // there is a routing name to claim (`subagent-prompt-runtime.ts:537-543` @v0.71.0).
        if self
            .session_identity
            .as_ref()
            .is_some_and(|identity| identity.routing_name.is_some())
        {
            api.subscribe_typed_bus(crate::tui::intercom::INTERCOM_SESSION_IDENTITY_EVENT);
        }
        // pi `registerToolBudget` subscribes `onRuntimeEvent("tool_call", …)` only when a budget
        // exists (`:172` returns early otherwise); `Dispatcher::no_subscribers` short-circuits an
        // event with no declared listener, so an un-budgeted child pays nothing for this.
        // `tool_result` is cyrup-only, and carries the soft nudge — see `on_event`.
        if self.tool_budget.is_some() {
            kinds.push(EventKind::ToolCall);
            kinds.push(EventKind::ToolResult);
        }
        // pi `registerPermissionGate` subscribes `onRuntimeEvent("tool_call", …)` only when a
        // policy decoded (`:285-287`). `EventKind` de-duplicates through the subscription bitset,
        // so a child with both a budget and a policy declares `tool_call` once.
        if self.permission_gate.is_some() {
            kinds.push(EventKind::ToolCall);
        }
        // G90 / pi `registerSteeringInbox`'s own `onRuntimeEvent` set
        // (`subagent-prompt-runtime.ts:441-464` @v0.43.0): `session_start` arms the poller,
        // `session_shutdown` disposes it, and the six turn-lifecycle events are the `activate`
        // triggers that set `canSteer` and flush immediately. Subscribed only when this child
        // actually has an inbox — `Dispatcher::no_subscribers` short-circuits the rest, so a
        // foreground child pays nothing for any of it (`message_update` in particular is
        // HIGH-FREQ).
        if self.steering.is_some() {
            kinds.extend_from_slice(&[
                EventKind::SessionStart,
                EventKind::SessionShutdown,
                // SUBA-049: `turn_start` joins the set, and it is not decoration — it is the only
                // event at which a parked `follow_up` can be released, so without it a
                // `mode:"follow_up"` steer would be acknowledged `queued` and never delivered.
                EventKind::TurnStart,
                EventKind::MessageStart,
                EventKind::MessageUpdate,
                EventKind::MessageEnd,
                EventKind::ToolExecStart,
                EventKind::ToolExecEnd,
                EventKind::TurnEnd,
            ]);
        }
        // pi `registerChildWatchdog`'s own five `onRuntimeEvent` registrations
        // (`watchdog/register-child.ts:89-115`). Subscribed only when the parent armed this child,
        // so an unwatched child pays nothing — `before_agent_start` is already in the set when a
        // prompt rewrite exists, and `EventKind` de-duplicates through the subscription bitset.
        if self.watchdog.is_some() {
            kinds.extend_from_slice(&[
                EventKind::SessionStart,
                EventKind::BeforeAgentStart,
                EventKind::TurnEnd,
                EventKind::AgentEnd,
                EventKind::SessionShutdown,
            ]);
        }
        // SUBA-232 / SUBA-231 — the child's `input` edge. Upstream's child has it for `bg_wait`
        // alone (`wait-tool.ts:31-35`, registered by `spr.ts:520`), so it is subscribed whenever
        // the wait is registered — every real child. An armed watchdog wants it too (the
        // `[CYRUP-DELTA]` at the `Input` arm in `on_event`).
        if self.wait_tool.is_some() || self.watchdog.is_some() {
            kinds.push(EventKind::Input);
        }
        // SUBA-045 / pi `onRuntimeEvent("agent_start", () => { refreshChildToolDiagnostic(pi); })`
        // (`subagent-prompt-runtime.ts:514-516`). Subscribed only when the parent armed the
        // diagnostic, so an agent with no explicit `tools:` allowlist declares no listener at all
        // and `Dispatcher::no_subscribers` short-circuits the event.
        if self.tool_diagnostic.is_some() {
            kinds.push(EventKind::AgentStart);
        }
        // SUBA-096 / pi `pi.on("before_provider_request", rewriteFastModeProviderRequest)`
        // (`fast-mode-extension.ts:9`), registered only when the parent loaded that extension —
        // i.e. only for a fast child.
        if self.fast_mode {
            kinds.push(EventKind::BeforeProviderRequest);
        }
        // The child-side auto-drain (`on_event`'s `AgentEnd` arm): upstream registers its
        // `onRuntimeEvent("agent_end", … drainOutstandingWork …)` in EVERY child, unconditionally
        // (`subagent-prompt-runtime.ts:488-491` @v0.43.0, `:490-500` @v0.68.0). This used to be
        // declared only inside the watchdog block above, so an UNARMED child — the common case —
        // never received `agent_end`, never drained, and abandoned its own background children
        // the moment its single turn ended. `EventKind` de-duplicates through the bitset.
        kinds.push(EventKind::AgentEnd);
        // SUBA-063 — pi `events.on(RUNTIME_EXTENSION_ACK_EVENT, acknowledge)` plus the two finalize
        // registrations, `onRuntimeEvent("agent_end", finalize)` / `("session_shutdown", finalize)`
        // (`subagent-prompt-runtime.ts:134-137` @v0.64.0). Declared only when armed.
        if self.runtime_acknowledgements.is_some() {
            api.subscribe_bus(
                crate::exec::runtime_acknowledged_extensions::RUNTIME_EXTENSION_ACK_EVENT,
            );
            kinds.push(EventKind::SessionShutdown);
        }
        api.subscribe(&kinds);
        Ok(())
    }

    /// G90: the late-bound capability backend, forwarded to the steering inbox — this is the whole
    /// mechanism by which a steered message reaches the child's model
    /// (`HostServices::send_user_message` → the session's injection pump →
    /// `AgentSession::prompt_with`, which steers while streaming). Without it the inbox drains into
    /// nothing.
    fn set_host_services(&self, services: Arc<dyn cyrup_ext::host::HostServices>) {
        if let Some(steering) = &self.steering {
            steering.bind_services(Arc::clone(&services));
        }
        // The child watchdog's warning sink resolves through this slot — without it a displayed
        // child warning has nowhere to go (pi's sink is `pi.sendMessage`, always available).
        *self
            .services
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(services);
    }

    /// SUBA-063 — pi's `acknowledge` listener on `pi.events` (`subagent-prompt-runtime.ts:121-126`
    /// @v0.64.0). Every other topic is ignored.
    async fn on_bus_event(
        &self,
        topic: &str,
        payload: &serde_json::Value,
        _ctx: &HostCtx,
    ) -> Result<(), cyrup_ext::ExtError> {
        if topic == crate::exec::runtime_acknowledged_extensions::RUNTIME_EXTENSION_ACK_EVENT
            && let Some(acknowledgements) = &self.runtime_acknowledgements
        {
            acknowledgements.acknowledge(payload);
        }
        Ok(())
    }

    /// SUBA-134 — pi's `pi.events.on(INTERCOM_SESSION_IDENTITY_EVENT, (request) => {
    /// request.claim(routingName); intercomIdClaimed = true; })` for a V1 request
    /// (`subagent-prompt-runtime.ts:537-542` @v0.71.0), run inline inside intercom's emit so the
    /// claim is settled before intercom picks the id it registers under.
    fn on_typed_bus_event(&self, topic: &str, event: &dyn std::any::Any) {
        if topic == crate::tui::intercom::INTERCOM_SESSION_IDENTITY_EVENT
            && let Some(request) =
                event.downcast_ref::<crate::tui::intercom::IntercomSessionIdentityRequestV1>()
            && let Some(identity) = &self.session_identity
            && let Some(routing_name) = &identity.routing_name
        {
            request.claim(routing_name);
            identity
                .claimed
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    async fn on_event(&self, ev: &HostEvent, _ctx: &HostCtx) -> HookOutcome {
        // SUBA-232 — the child wait lists under the SESSION's cwd, which only an event carries.
        if let Some(source) = &self.wait_source {
            source.observe_session_cwd(&_ctx.cwd);
        }
        // SUBA-063 — pi's `finalize` on `agent_end` / `session_shutdown`
        // (`subagent-prompt-runtime.ts:127-137` @v0.64.0), registered FIRST in
        // `registerSubagentPromptRuntime` (`:451` @v0.68.0), so it runs ahead of this runtime's
        // other `agent_end` work — the drain included, which can block for a long time. Idempotent:
        // only the first of the two events writes.
        if matches!(
            ev,
            HostEvent::AgentEnd { .. } | HostEvent::SessionShutdown { .. }
        ) && let Some(acknowledgements) = &self.runtime_acknowledgements
        {
            acknowledgements.finalize();
        }
        // SUBA-096 — the fast-mode rewrite. `before_provider_request` has no other meaning for this
        // runtime, so it returns here rather than falling through.
        if let HostEvent::BeforeProviderRequest { payload } = ev {
            if !self.fast_mode {
                return HookOutcome::Noop;
            }
            return HookOutcome::Mutate(EventPatch::ProviderRequest(
                rewrite_fast_mode_provider_request(payload),
            ));
        }
        // SUBA-232 / SUBA-231 — an operator's (or a parent's) message sent while this child streams.
        // Observe-only and synchronous, as the orchestrator's `Input` arm
        // (`extension/host/native_impl.rs`): it ends this child's open waits, joins an armed
        // watchdog's scope, and falls through, so the submission is queued unchanged. Both callees
        // apply the ONE admission rule, [`crate::mid_run_input::admits`] — not extension-sourced,
        // carrying a streaming behavior — so neither re-derives it here.
        //
        // A parent's steer reaches this arm through the steering inbox's
        // `services.send_user_message(…, Some(Steer|FollowUp))`, which the host labels interactive
        // and, while this child streams, carries the behavior — pi's `ChildSession.steer`/`followUp`
        // (`run-child-session.ts:694-706`, `child-session.ts:579-580` @ad11b7ab), whose source
        // defaults to `interactive` (`agent-session.ts:2211-2232` @f1b2e77f5). That holds only
        // while the inbox keeps a non-extension source (`SEAM-172`'s Fix says so).
        if let HostEvent::Input {
            text,
            source,
            streaming_behavior,
            ..
        } = ev
        {
            // pi `wait-tool.ts:31-35`: the child's `bg_wait` listener.
            if let Some(waits) = &self.user_input_waits {
                waits.on_input(*source, *streaming_behavior);
            }
            // `[CYRUP-DELTA]` SUBA-231 — beyond upstream, on purpose. pi's child watchdog
            // subscribes no `input` (`register-child.ts:99-134` @ad11b7ab makes seven
            // `onRuntimeEvent` registrations, none of them `input`), so a child steered mid-run
            // keeps only its launch task in scope, and its next boundary review can flag the work
            // the steer asked for as scope drift — pushing the child to drop the change the
            // operator wanted. cyrup records the steer as the orchestrator's watchdog records the
            // operator's (SUBA-198, pi `register-main.ts:406`, `runtime.ts:514-516`).
            if let Some(watchdog) = &self.watchdog {
                watchdog
                    .runtime()
                    .handle_user_input(text, *source, *streaming_behavior);
            }
        }
        // G90 / pi `registerSteeringInbox`'s handlers (`subagent-prompt-runtime.ts:441-469`). Run
        // FIRST and always fall through: every one of these events also has (or may later grow) a
        // meaning for the other halves of this runtime, and steering is a pure side effect that
        // must never swallow another handler's `HookOutcome`.
        if let Some(steering) = &self.steering {
            match ev {
                HostEvent::SessionStart { .. } => steering.start(),
                HostEvent::SessionShutdown { .. } => steering.dispose().await,
                // SUBA-049: `turn_start` and `turn_end` are no longer plain `activate` triggers —
                // they are the follow-up queue's clock (pi `:449-462`). `turn_start` releases ONE
                // ready follow-up into the turn that is beginning; `turn_end` makes the rest
                // eligible for the next one. Both still `activate` afterwards, exactly as upstream's
                // handlers `return activate()`.
                HostEvent::TurnStart { .. } => steering.on_turn_start().await,
                HostEvent::TurnEnd { .. } => steering.on_turn_end().await,
                HostEvent::MessageStart { .. }
                | HostEvent::MessageUpdate { .. }
                | HostEvent::MessageEnd { .. }
                | HostEvent::ToolExecStart { .. }
                | HostEvent::ToolExecEnd { .. } => steering.activate().await,
                _ => {}
            }
        }
        // SUBA-045 / pi `onRuntimeEvent("agent_start", …)` (`subagent-prompt-runtime.ts:496-501`
        // @v0.71.0). Falls through like the two blocks around it: `agent_start` has no blocking
        // `HookOutcome`, so the refusal is an abort of the run (see `refresh_tool_diagnostic`).
        if matches!(ev, HostEvent::AgentStart) {
            self.refresh_tool_diagnostic();
        }
        // pi `registerChildWatchdog`'s handlers (`watchdog/register-child.ts:89-115`). Like the
        // steering block above they run FIRST and always fall through: the watchdog observes, it
        // never blocks or mutates, so it must not swallow another handler's `HookOutcome`.
        if let Some(watchdog) = &self.watchdog {
            match ev {
                HostEvent::SessionStart { .. } => watchdog.handle_session_start(&_ctx.cwd),
                HostEvent::BeforeAgentStart {
                    prompt,
                    system_prompt,
                    ..
                } => watchdog.handle_before_agent_start(
                    &serde_json::json!({ "prompt": prompt, "systemPrompt": system_prompt }),
                    &_ctx.cwd,
                ),
                HostEvent::TurnEnd {
                    message,
                    tool_results,
                    ..
                } => watchdog.handle_turn_end(
                    &crate::watchdog::turn_delta::watchdog_turn_end_event(message, tool_results),
                    &_ctx.cwd,
                ),
                // UW-3 — under a declared model-review wait: the dispatcher's 5 s handler budget
                // would otherwise drop the review, and with it the terminal status the parent's
                // drain is holding for.
                HostEvent::AgentEnd { .. } => watchdog.handle_agent_end_in_handler(_ctx).await,
                HostEvent::SessionShutdown { .. } => watchdog.handle_session_shutdown(),
                _ => {}
            }
        }
        // pi's child-side auto-drain (`subagent-prompt-runtime.ts:488-491`):
        //
        // ```ts
        // onRuntimeEvent("agent_end", async (_event, ctx) => {
        //   if ((ctx as { hasUI?: boolean } | undefined)?.hasUI === true) return;
        //   await drainOutstandingWork({ state: waitState, events: pi.events });
        // });
        // ```
        //
        // Registered after `registerChildWatchdog` (`:477`), so it runs after the watchdog block
        // above — pi's runner walks handlers in registration order. Upstream writes the headless
        // gate as a strict `=== true` early-return here and as `!ctx.hasUI` in the parent; with
        // cyrup's `has_ui: bool` the two are identical. This is the site that matters for a NESTED
        // subagent that itself spawned background children: without it a child's grandchildren are
        // abandoned when the child's single turn ends (`docs/gap-analysis/PARITY-GAPS.md` VL-S8).
        //
        // The session identity is upstream's `waitState.currentSessionId` (resolved from the
        // session manager); cyrup reads it off the late-bound host services. Absent identity is
        // pi's `auto-drain.ts:39` refusal — nothing scoping-safe to drain — minus the throw, which
        // `on_event`'s `HookOutcome` cannot carry. No completion bus: a child process installs no
        // results watcher, so the wait runs in upstream's own documented no-bus polling shape.
        if matches!(ev, HostEvent::AgentEnd { .. }) && !_ctx.has_ui {
            let services = self
                .services
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let session_id = crate::identity::SessionId::parse_opt(
                services
                    .as_ref()
                    .and_then(|services| services.session_id())
                    .as_deref(),
            );
            if let Some(session_id) = session_id {
                let roots = self
                    .roots
                    .clone()
                    .unwrap_or_else(crate::paths::Roots::from_env);
                let artifact_roots = crate::background::run_artifact_roots_in(&roots, &_ctx.cwd);
                let probe = crate::background::auto_drain::FsDrainProbe {
                    async_root: artifact_roots.async_root,
                    results_dir: artifact_roots.results_dir,
                };
                let waiter = crate::background::auto_drain::SubagentDrainWaiter {
                    // `enabled: true` — the drain ignores the `bg_wait` TOOL's config gate, exactly
                    // as in the parent site (pi checks `deps.enabled === false` and the drain
                    // never sets it, `subagent-wait.ts:547`).
                    deps: crate::background::wait::WaitDeps::for_cwd(
                        &_ctx.cwd,
                        true,
                        Some(session_id.as_str().to_string()),
                        &roots,
                    )
                    // The drain's literal flags (`auto-drain.ts:61-63`).
                    .with_stop_on_attention(false)
                    .with_fail_on_failed_runs(true)
                    .with_fail_on_attention(true),
                };
                // Under a declared auto-drain wait, exactly as the parent site: without it the
                // dispatcher's 5 s handler budget drops the drain and abandons the grandchildren.
                if let Err(message) =
                    crate::background::auto_drain::drain_outstanding_work_in_handler(
                        _ctx,
                        &session_id,
                        crate::background::auto_drain::DEFAULT_AUTO_DRAIN_TIMEOUT_MS,
                        &crate::time::now_epoch_millis,
                        &probe,
                        &waiter,
                    )
                    .await
                {
                    // [CYRUP-DELTA in mechanism, not in behaviour] as at the parent site: upstream
                    // throws, pi's runner catches it (`runner.ts:869-878`) and the headless
                    // `onError` listener prints one stderr line (`print-mode.ts:101-103`) — so the
                    // equivalent diagnostic is emitted here directly, and the drain has still been
                    // awaited.
                    tracing::warn!(%message, "child auto-drain at agent_end did not complete");
                }
            }
        }
        // pi `registerPermissionGate`'s `tool_call` handler (`subagent-prompt-runtime.ts:288-304`).
        // It runs BEFORE the tool-budget handler below because upstream registers the two in that
        // order (`:475-476`) and pi's runner walks handlers in registration order
        // (`coding-agent/src/core/extensions/runner.ts:805-811`) — so a call the policy refuses is
        // never counted against the budget.
        if let Some(gate) = &self.permission_gate
            && let HostEvent::ToolCall { name, input, .. } = ev
            && let Some(reason) = gate.evaluate(name, input).await
        {
            return HookOutcome::Block {
                reason: Some(reason),
                // pi's `ToolCallEventResult.terminate` is `undefined` on every refusal it emits
                // (`extensions/types.ts:1072-1079` @v0.84.1); a permission refusal asks for THIS
                // call to be blocked, not for the batch to end.
                terminate: TerminateHint::Unspecified,
            };
        }
        // SUBA-134 — pi `before_agent_start`'s `pi.setSessionName(childSessionName)`
        // (`subagent-prompt-runtime.ts:547-550` @v0.71.0), ahead of the prompt rewrite: the
        // readable name once intercom has claimed the routing name as the session's id, the
        // routing name otherwise (an intercom that routes by name still finds the child).
        if let HostEvent::BeforeAgentStart { .. } = ev
            && let Some(identity) = &self.session_identity
            && let Some(name) = identity.name_to_apply()
            && let Some(services) = self
                .services
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        {
            services.set_session_name(name);
        }
        match ev {
            // pi `:323-341`.
            // SUBA-100 — a placed child: the bridge's `before_agent_start` (`herdr-pi-bridge.ts:
            // 119` @v0.68.0) — the REMOTE agent's prompt under its own context policy — plus
            // `setActiveTools(resolved.tools)` (`:120`).
            HostEvent::BeforeAgentStart { system_prompt, .. }
                if self.placed_resources.is_some() =>
            {
                let Some(placed) = &self.placed_resources else {
                    return HookOutcome::Noop;
                };
                // SUBA-219 — `system_prompt` was built for the tools that were active before this
                // handler set them, and the replacement it returns wins over the base the session
                // rebuilds afterwards (the shape `PERM-036` fixed for the permission system). pi's
                // bridge calls `setActiveTools(resolved.tools)` in its `configure` frame handler,
                // before any prompt exists, and its `before_agent_start` handler only rewrites the
                // prompt it is handed (`herdr-pi-bridge.ts` @v0.74.0), so the prompt it rewrites is
                // already the one for those tools; here the prompt for the tools just set is read
                // back, as long as no handler ahead of this one has edited the text, whose edit it
                // would drop.
                let mut rebuilt: Option<String> = None;
                if let Some(tools) = &placed.tools
                    && let Some(services) = self
                        .services
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                {
                    let before = services.system_prompt();
                    services.set_active_tools(tools);
                    if before.as_deref() == Some(system_prompt.as_str()) {
                        rebuilt = services.system_prompt();
                    }
                }
                let system_prompt = rebuilt.as_deref().unwrap_or(system_prompt);
                let rewrite = self.rewrite.as_ref();
                HookOutcome::Mutate(EventPatch::SystemPromptAndInject {
                    system: Some(placed.system_prompt(
                        system_prompt,
                        rewrite.and_then(|opts| opts.global_agent_dir.clone()),
                        rewrite.is_some_and(|opts| opts.fanout_child),
                        rewrite.is_some_and(|opts| opts.structured_output),
                    )),
                    inject: Vec::new(),
                    options: None,
                })
            }
            HostEvent::BeforeAgentStart { system_prompt, .. } => {
                let Some(opts) = &self.rewrite else {
                    return HookOutcome::Noop;
                };
                let rewritten = rewrite_subagent_prompt(system_prompt, opts);
                // pi `:339`: an unchanged prompt returns nothing rather than a no-op mutation.
                if rewritten == *system_prompt {
                    HookOutcome::Noop
                } else {
                    HookOutcome::Mutate(EventPatch::SystemPromptAndInject {
                        system: Some(rewritten),
                        inject: Vec::new(),
                        options: None,
                    })
                }
            }
            // pi `registerToolBudget`'s `tool_call` handler (`:175-189`): count the call, fire the
            // one-time soft nudge, then BLOCK when the hard limit has been passed and this tool is
            // in the block set.
            HostEvent::ToolCall { call_id, name, .. } => {
                let Some(guard) = &self.tool_budget else {
                    return HookOutcome::Noop;
                };
                let Ok(mut state) = guard.state.lock() else {
                    // A poisoned lock must never be the thing that kills a child run; a budget is
                    // advisory scaffolding, so degrade to "allow".
                    return HookOutcome::Noop;
                };
                state.tool_count = state.tool_count.saturating_add(1);
                let tool_count = state.tool_count;
                if let Some(soft) = guard.budget.soft
                    && tool_count >= soft
                    && !state.soft_nudged
                {
                    state.soft_nudged = true;
                    // **[CYRUP-DELTA] — nudge transport only.** pi delivers the soft nudge via
                    // `pi.sendUserMessage(text, { deliverAs: "steer" })` (`:183`), a channel an
                    // event-tier `HostCtx` does not expose (`HostCtx` is data-only; there is no
                    // steer seam inside the loop). The nudge is therefore queued against THIS
                    // call's id and appended to its tool RESULT below — the same text, reaching
                    // the model at the same point in the transcript (immediately after the
                    // triggering call), in-band instead of out-of-band. pi's own comment calls the
                    // nudge advisory and the block authoritative; the block below is byte-identical
                    // to pi either way.
                    state.pending_nudge = Some((
                        call_id.clone(),
                        crate::exec::tool_budget::tool_budget_soft_nudge(&guard.budget, tool_count),
                    ));
                }
                if crate::exec::tool_budget::should_block_tool_for_budget(
                    &guard.budget,
                    name,
                    tool_count,
                ) {
                    return HookOutcome::Block {
                        reason: Some(crate::exec::tool_budget::tool_budget_blocked_message(
                            &guard.budget,
                            name,
                            tool_count,
                        )),
                        // A budget block exists so the child can FINALIZE with the tools left to
                        // it (`tool-budget.ts`'s `block` list), so it must not hint termination.
                        terminate: TerminateHint::Unspecified,
                    };
                }
                HookOutcome::Noop
            }
            // The soft-nudge delivery half of the `[CYRUP-DELTA]` above: append the queued nudge to
            // the result of the call that crossed the threshold, then clear it so it fires once.
            HostEvent::ToolResult {
                call_id, content, ..
            } => {
                let Some(guard) = &self.tool_budget else {
                    return HookOutcome::Noop;
                };
                let Ok(mut state) = guard.state.lock() else {
                    return HookOutcome::Noop;
                };
                let Some((pending_id, _)) = &state.pending_nudge else {
                    return HookOutcome::Noop;
                };
                if pending_id != call_id {
                    return HookOutcome::Noop;
                }
                let Some((_, nudge)) = state.pending_nudge.take() else {
                    return HookOutcome::Noop;
                };
                let mut content = content.clone();
                content.push(cyrup_core::Content::Text {
                    text: nudge.into(),
                    text_signature: None,
                });
                HookOutcome::Mutate(EventPatch::ToolResult {
                    content: Some(content),
                    details: None,
                    structured_content: None,
                    is_error: None,
                    usage: None,
                    terminate: None,
                })
            }
            // pi `:317-321`.
            HostEvent::Context { messages } => {
                match strip_parent_only_subagent_messages(
                    messages,
                    self.preserve_fanout_tool_history,
                ) {
                    Some(messages) => HookOutcome::Mutate(EventPatch::Context { messages }),
                    None => HookOutcome::Noop,
                }
            }
            _ => HookOutcome::Noop,
        }
    }
}

/// Build the child-side runtime from this process's environment, or `None` when this process is not
/// a subagent child at all.
///
/// Two independent halves, matching pi — which loads `subagent-prompt-runtime.ts` into EVERY
/// subagent child (`runs/shared/pi-args.ts:141-143`) and then gates each half on its own vars:
///
/// * the `structured_output` tool needs BOTH structured vars (`:281`), plus a schema file that
///   reads and parses;
/// * the prompt rewrite needs at least ONE of the three child flags to be DEFINED (`:333`).
///
/// Every subagent child (`CYRUP_SUBAGENT_CHILD=1`) also gets the runtime for its own `bg_wait`
/// (SUBA-232, pi `subagent-prompt-runtime.ts:520` @ad11b7ab), so a child is never `None`; a process
/// that is not a child and arms no half gets `None` and carries no extra surface. A malformed schema
/// is deliberately not a hard failure: the parent already validated it, so an unreadable file
/// child-side means the private temp dir is gone, and failing the child over it would turn a
/// recoverable "structured output missing" into an unexplained startup crash.
///
/// # Errors
/// CFG-080: a [`crate::exec::tool_budget::TOOL_BUDGET_ENV`] payload that fails to decode is
/// refused rather than dropped — see [`prompt_runtime_from_env`].
pub fn prompt_runtime_extension_for_env() -> Result<Option<Arc<dyn NativeExtension>>, String> {
    // The roots are read with `var_os`, as the executor's (`Roots::from_config_dirs`) are: a
    // `String` lookup would drop a non-UTF-8 `CYRUP_HOME` and list a different partition.
    Ok(prompt_runtime_from_env_with_roots(
        &|key| std::env::var(key).ok(),
        crate::paths::Roots::from_env(),
    )?
    .map(|runtime| Arc::new(runtime) as Arc<dyn NativeExtension>))
}

/// The env-injected form of [`prompt_runtime_extension_for_env`] — the whole decision as a pure
/// function of a lookup, so it is testable without mutating process-global environment state.
///
/// # Errors
/// As [`prompt_runtime_extension_for_env`].
pub fn prompt_runtime_extension_from(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<Arc<dyn NativeExtension>>, String> {
    Ok(prompt_runtime_from_env(get)?.map(|runtime| Arc::new(runtime) as Arc<dyn NativeExtension>))
}

/// [`prompt_runtime_extension_from`] before the trait object is erased — the same decision, typed,
/// so a caller (and a test) can inspect which halves actually armed.
///
/// # Errors
/// CFG-080: pi's `decodeToolBudgetEnv` THROWS out of the registration function
/// (`subagent-prompt-runtime.ts:693`, `tool-budget.ts:74-80` @v0.64.0), so an undecodable tool
/// budget is a construction failure here too — the message is pi's own, and no runtime is built.
pub fn prompt_runtime_from_env(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<SubagentPromptRuntime>, String> {
    prompt_runtime_from_env_with_roots(
        get,
        crate::paths::Roots::from_lookup(&|key| get(key).map(std::ffi::OsString::from)),
    )
}

/// [`prompt_runtime_from_env`] with the child's run roots handed in: production passes
/// [`crate::paths::Roots::from_env`] ([`prompt_runtime_extension_for_env`]), a test the roots its
/// lookup names. They are the roots the child's `bg_wait` and its `agent_end` drain list under.
///
/// # Errors
/// As [`prompt_runtime_from_env`].
pub fn prompt_runtime_from_env_with_roots(
    get: &dyn Fn(&str) -> Option<String>,
    roots: crate::paths::Roots,
) -> Result<Option<SubagentPromptRuntime>, String> {
    let non_empty = |key: &str| get(key).filter(|value| !value.trim().is_empty());

    let capture = non_empty(STRUCTURED_OUTPUT_CAPTURE_ENV);
    let tool = match (&capture, non_empty(STRUCTURED_OUTPUT_SCHEMA_ENV)) {
        (Some(capture), Some(schema_path)) => std::fs::read(&schema_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .map(|schema| {
                let tool = StructuredOutputTool::new(schema, PathBuf::from(capture));
                // SUBA-105 — the acceptance report channel the parent armed (pi
                // `structuredOutput.acceptanceReport`, `child-launch.ts:276-278` @v0.68.0): both
                // the path and a recognised mode, or no `acceptanceReport` parameter at all.
                let tool = match (
                    non_empty(crate::exec::structured::STRUCTURED_OUTPUT_ACCEPTANCE_REPORT_ENV),
                    non_empty(
                        crate::exec::structured::STRUCTURED_OUTPUT_ACCEPTANCE_REPORT_MODE_ENV,
                    )
                    .as_deref()
                    .and_then(crate::exec::acceptance::model::AcceptanceReportMode::from_wire),
                ) {
                    (Some(path), Some(mode)) => {
                        tool.with_acceptance_report(PathBuf::from(path), mode)
                    }
                    _ => tool,
                };
                Arc::new(tool)
            }),
        _ => None,
    };

    let inherit_project_context = read_boolean_env(get, INHERIT_PROJECT_CONTEXT_ENV);
    // SUBA-101 — pi `const { inheritProjectContext, inheritGlobalContext, inheritSkills } = config`
    // (`subagent-prompt-runtime.ts:530` @v0.68.0).
    let inherit_global_context = read_boolean_env(get, INHERIT_GLOBAL_CONTEXT_ENV);
    let inherit_skills = read_boolean_env(get, INHERIT_SKILLS_ENV);
    let fanout_child = read_boolean_env(get, FANOUT_CHILD_ENV);
    // pi `:533`: all four undefined => no rewrite at all.
    let rewrite = (inherit_project_context.is_some()
        || inherit_global_context.is_some()
        || inherit_skills.is_some()
        || fanout_child.is_some())
    .then(|| PromptRewriteOptions {
        inherit_project_context: inherit_project_context.unwrap_or(true),
        inherit_global_context: inherit_global_context.unwrap_or(true),
        // Filled below, once this child's agent dir is resolved from the same `get`.
        global_agent_dir: None,
        inherit_skills: inherit_skills.unwrap_or(true),
        fanout_child: fanout_child == Some(true),
        // pi `:111` gates the appended instruction on the CAPTURE var alone.
        structured_output: capture.is_some(),
    });

    // pi `registerNativeSupervisorClient` (`subagent-prompt-runtime.ts:240` →
    // `native-supervisor-channel.ts:294-311`): a child with a resolvable supervisor channel gets a
    // `contact_supervisor` that needs no broker, no socket and no intercom opt-in. See
    // [`crate::native_supervisor::native_child_client_should_register`] for why the second term
    // stands in for upstream's `!hasTool(pi, "contact_supervisor")`.
    let agent_dir =
        crate::native_supervisor::intercom_agent_dir_from(get, std::env::current_dir().ok());
    // SUBA-101 — pi `getAgentDir()` inside `isGlobalContextFile`: the global strip compares against
    // the agent dir THIS child's env resolves, the one its own context loader read `AGENTS.md` from.
    let rewrite = rewrite.map(|options| PromptRewriteOptions {
        global_agent_dir: Some(agent_dir.clone()),
        ..options
    });
    // SUBA-100 — a placed child resolves its agent, skills, reads and memory against THIS
    // machine's checkout while its extensions are built, so an unresolvable one refuses the launch
    // before the first turn (pi's bridge `configure` throw).
    let placed_resources = crate::placement::remote_resources::resources_from_env(
        get,
        &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    )?;
    // SUBA-100 — pi's bridge registers its own `contact_supervisor` in a placed child
    // (`herdr-pi-bridge.ts:62-78`): the parent is reached through the placed run's relay, never
    // through a broker on the machine, so the native file channel registers regardless.
    let child_metadata = crate::native_supervisor::read_child_metadata_from(get).filter(|_| {
        placed_resources.is_some()
            || crate::native_supervisor::native_child_client_should_register_from(get, &agent_dir)
    });
    let supervisor_tool = child_metadata.clone().map(|metadata| {
        Arc::new(crate::native_supervisor::NativeContactSupervisorTool::new(
            metadata,
        ))
    });
    // G106, upstream's SECOND child registration (`native-supervisor-channel.ts:305-321`), layered
    // ON TOP of `contact_supervisor` exactly as `registerNativeSupervisorFallbackOnce` layers it
    // (`subagent-prompt-runtime.ts:501-506`): the same channel under the bare name `intercom`,
    // registered only when this agent's own declared `tools:` allowlist asked for a tool by that
    // name (`:513`). A plain child gets `contact_supervisor` alone, as upstream.
    let intercom_fallback = child_metadata
        .filter(|_| {
            crate::native_supervisor::native_child_intercom_fallback_should_register(
                get, &agent_dir,
            )
        })
        .map(|metadata| {
            Arc::new(crate::native_supervisor::NativeChildIntercomTool::new(
                metadata,
            ))
        });

    // pi `:693` @v0.64.0: `registerToolBudget(pi, decodeToolBudgetEnv(process.env[TOOL_BUDGET_ENV],
    // { allowZero: process.env[TOOL_BUDGET_ZERO_AUTH_ENV] === "1" }))` — CFG-067: the zero-budget
    // authorisation is read from the same env the budget arrives in, so a `hard: 0` payload is
    // honoured only when the parent said so and rejected otherwise.
    //
    // CFG-080: the rejection PROPAGATES. `decodeToolBudgetEnv` throws (`tool-budget.ts:74-80`
    // @v0.64.0) out of `registerSubagentPromptRuntime`, and pi's loader catches that throw,
    // `load.discard()`s every registration the factory had already made and records
    // `Failed to load extension: …` (`pi/packages/coding-agent/src/core/extensions/loader.ts:545-587`
    // @v0.84.4) — so the one payload the `hard: 0` authorisation exists to gate can never reach a
    // running child. Dropping it with a `tracing::warn!` (this crate until CFG-080) inverted that:
    // an UNAUTHORISED `{"hard":0}` was exactly such a decode error, and it disabled the budget
    // entirely instead of enforcing it.
    //
    // The blast radius is upstream's. `crates/cyrup/src/session_launch.rs`'s `quarantine` turns
    // this `Err` into a `cyrup_ext::QuarantinedNative` standing in for this extension: it
    // registers nothing (pi's `load.discard()` is therefore exact) and fails `init`, which the
    // session builder's EXT-S01 containment records as a fatal
    // `Failed to load extension "subagent-prompt-runtime": …` and then keeps attaching the other
    // built-ins. Session built without this extension, error reported, exit 1 — pi's
    // `main.ts:914-922`, statement for statement. This used to travel out of the launch path
    // instead, so the typo-class failure took the whole launch with it.
    //
    // **[CYRUP-DELTA] on the TRIGGER, in the safe direction.** This decode runs before the
    // inertness check below, so `attach_native_extensions` consults it unconditionally and a stray
    // or stale `CYRUP_SUBAGENT_TOOL_BUDGET` quarantines this extension in a TOP-LEVEL launch too,
    // where pi has no `subagent-prompt-runtime` extension loaded at all and therefore nothing to
    // fail. Only a parent process writes that variable, so its presence in a top-level environment
    // is already evidence the environment is not the one this process was handed — which is the
    // case this arm exists to refuse, not one to make an exception for. The radius of the refusal
    // itself no longer differs, only the set of environments that trips it.
    let tool_budget = crate::exec::tool_budget::decode_tool_budget_env(
        get(crate::exec::tool_budget::TOOL_BUDGET_ENV).as_deref(),
        crate::exec::tool_budget::HardMinimum::from_env(get),
    )?;

    // G90 / pi `:194-195`: `const steerInbox = process.env[SUBAGENT_STEER_INBOX_ENV]?.trim(); if
    // (!steerInbox) return;`. A blank value is the same as unset, which is what makes the trim
    // load-bearing rather than cosmetic — an empty path would otherwise resolve to the process cwd
    // and a poller would drain unrelated files from it.
    let steer_inbox = non_empty(STEER_INBOX_ENV).map(PathBuf::from);

    // SUBA-049 / pi `:334-337`: the return path, read with the same trim-and-treat-blank-as-unset
    // rule as the inbox, and each independently optional exactly as upstream's two `?.trim()`
    // reads are. `childIndex` defaults to 0 rather than being rejected: upstream guards every write
    // with `Number.isInteger(childIndex) && childIndex >= 0` and silently skips otherwise, and a
    // single top-level run's only child IS index 0 — so a missing var means "the one child",
    // not "no acknowledgment".
    let steer_ack_dir = non_empty(STEER_ACK_DIR_ENV).map(PathBuf::from);
    let steer_capability_path = non_empty(STEER_CAPABILITY_ENV).map(PathBuf::from);
    let steer_child_index = non_empty(crate::spawn::nested_events::CHILD_INDEX_ENV)
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(0);

    // pi `registerChildWatchdog(pi)` (`subagent-prompt-runtime.ts:477`), which reads
    // `process.env[CHILD_WATCHDOG_CONFIG_ENV]` itself. `None` for every child the orchestrator did
    // not arm, which is the default.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let raw_watchdog_config = non_empty(crate::watchdog::child_status::CHILD_WATCHDOG_CONFIG_ENV);
    let services: Arc<std::sync::Mutex<Option<Arc<dyn cyrup_ext::host::HostServices>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let sink_services = Arc::clone(&services);
    // `review: createMainWatchdogReview(() => currentContext, { getThinkingLevel: () =>
    // pi.getThinkingLevel() })` (`register-child.ts:77`). Passing `None` here left the child on
    // `InertWatchdogReview` — a runtime that resolves no model, calls nothing and reports every
    // boundary clean, so an armed child was watched in name only. The review is built only when
    // the child is actually armed, since constructing it opens the process's `auth.json`.
    let child_review = raw_watchdog_config
        .as_ref()
        .map(|_| child_watchdog_review(&cwd, &services));
    let watchdog = crate::watchdog::register_child::register_child_watchdog(
        raw_watchdog_config.as_deref(),
        &cwd,
        Arc::new(move || {
            sink_services
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }),
        child_review,
        crate::watchdog::register_child::stdout_status_sink(),
    );

    // pi `registerPermissionGate(pi)` (`subagent-prompt-runtime.ts:475`), which reads
    // `process.env[PERMISSION_POLICY_ENV]` itself (`:285`).
    let permission_policy = non_empty(crate::watchdog::permission_arbiter::PERMISSION_POLICY_ENV);
    let permission_audit_path =
        non_empty(crate::watchdog::permission_arbiter::PERMISSION_AUDIT_PATH_ENV)
            .map(PathBuf::from);
    // The arbiter's own model registry — the same `auth.json`-backed one the review builds from, so
    // `hasConfiguredAuth` answers about the process's real credentials (`review.ts:107-109`).
    let arbiter_registry: Arc<dyn crate::watchdog::model_selection::WatchdogModelRegistry> =
        Arc::new(
            crate::watchdog::model_selection::BuiltinWatchdogModelRegistry::new(
                crate::watchdog::register_main::watchdog_config_dirs().as_ref(),
            ),
        );
    let arbiter_session_registry = Arc::clone(&arbiter_registry);
    let arbiter_services = Arc::clone(&services);
    let arbiter_session_services = Arc::clone(&services);
    let child_wait_services = Arc::clone(&services);

    let runtime = SubagentPromptRuntime::from_parts(tool, rewrite, fanout_child == Some(true))
        .with_supervisor_tool(supervisor_tool)
        .with_intercom_fallback(intercom_fallback)
        .with_tool_budget(tool_budget)
        .with_steering_channel(
            steer_inbox,
            steer_ack_dir,
            steer_capability_path,
            steer_child_index,
        )
        .with_permission_gate(
            permission_policy.as_deref(),
            raw_watchdog_config,
            permission_audit_path,
            // UW-5 — `createWatchdogPermissionArbiter()` with no `streamFn` override
            // (`permission-arbiter.ts:156 @v0.68.0`): the REAL nested turn. This is the single
            // production arbiter site; with the previous `NoDecisionPermissionAgent` every
            // `ask`-tier tool inside a subagent denied as `malformed`, so a delegated agent under a
            // merged policy was silently capped.
            Arc::new(
                crate::watchdog::permission_arbiter::ModelTurnPermissionAgent::new(
                    arbiter_registry,
                    Arc::new(crate::watchdog::review::AmbientReviewAuth),
                    child_services_fn(&arbiter_services),
                ),
            ),
            // GAP-1 — `request.ctx` (`:96 @v0.68.0`). Without this the arbiter resolves no model in
            // the default configuration and the ask denies anyway, with a different sentence.
            Some(child_watchdog_session_context(
                &arbiter_session_services,
                &arbiter_session_registry,
            )),
        )
        .with_watchdog(watchdog, services)
        // SUBA-045 / pi's `agent_start` tool check (`subagent-prompt-runtime.ts:496-501` @v0.71.0),
        // armed from the pair of env vars the parent writes at `pi-args.ts:610-616`.
        .with_tool_diagnostic(get)
        // SUBA-096 — pi loads `fast-mode-extension.ts` into the child only when the launch plan
        // resolved fast mode; the parent's equivalent decision arrives as `FAST_MODE_ENV = "1"`.
        .with_fast_mode(get(FAST_MODE_ENV).as_deref() == Some("1"))
        // SUBA-063 — pi `registerRuntimeExtensionAcknowledgements(pi)` (`:451` @v0.68.0, env-read at
        // `:117` @v0.64.0).
        .with_runtime_acknowledgements(get)
        .with_placed_resources(placed_resources)
        // SUBA-134 — pi `config.intercomSessionName` / `config.sessionName`.
        .with_session_identity(ChildSessionIdentity::from_env(get))
        // SUBA-232 — pi `subagent-prompt-runtime.ts:520` @ad11b7ab. Every real child — and only a
        // real child: the parent writes `CHILD_ENV = "1"` on every spawn, and a process without it
        // is a top-level session whose `bg_wait` is the subagents extension's `Full` arm (which
        // loads first, so a second registration here would be a first-wins conflict).
        .with_wait_tool(child_wait_tool(
            get,
            &cwd,
            &child_wait_services,
            roots.clone(),
        ))
        .with_roots(roots);

    if runtime.is_inert() {
        return Ok(None);
    }
    Ok(Some(runtime))
}

/// SUBA-232 — the child's `bg_wait` and the user-input set it registers in, or `None` outside a
/// real subagent child. `services` is the runtime's late-bound slot (the session id is read off it
/// per call); `cwd` is the child session's own, the partition its async launches land under.
fn child_wait_tool(
    get: &dyn Fn(&str) -> Option<String>,
    cwd: &Path,
    services: &Arc<std::sync::Mutex<Option<Arc<dyn cyrup_ext::host::HostServices>>>>,
    roots: crate::paths::Roots,
) -> Option<ChildWait> {
    if get(crate::spawn::nested_events::CHILD_ENV).as_deref() != Some("1") {
        return None;
    }
    let waits = crate::background::wait::UserInputWaits::default();
    // `roots` is the runtime's one value, which its `agent_end` drain lists under too
    // ([`SubagentPromptRuntime::with_roots`]).
    let source = crate::extension::wait_tool::ChildWaitSource::new(
        Arc::clone(services),
        roots,
        waits.clone(),
    );
    let enabled = crate::extension::wait_tool::WaitTool::resolve_child_enabled(
        get(crate::background::wait::WAIT_TOOL_ENABLED_ENV).as_deref(),
    );
    Some(ChildWait {
        tool: Arc::new(crate::extension::wait_tool::WaitTool::new_child(
            source.clone(),
            cwd.to_path_buf(),
            enabled,
        )),
        waits,
        source,
    })
}

/// SUBA-232 — the child's `bg_wait`, the user-input set its calls register in, and the source it
/// reads the session's cwd and id from: the three handles the runtime keeps.
pub struct ChildWait {
    tool: Arc<crate::extension::wait_tool::WaitTool>,
    waits: crate::background::wait::UserInputWaits,
    source: crate::extension::wait_tool::ChildWaitSource,
}

/// `createMainWatchdogReview(() => currentContext, { getThinkingLevel: () => pi.getThinkingLevel()
/// })` for the CHILD role (`register-child.ts:77`) — the same review the orchestrator binds, over
/// the same late-bound capability slot the child's warning sink already resolves through.
fn child_watchdog_review(
    cwd: &Path,
    services: &Arc<std::sync::Mutex<Option<Arc<dyn cyrup_ext::host::HostServices>>>>,
) -> Arc<dyn crate::watchdog::runtime::WatchdogReview> {
    let registry: Arc<dyn crate::watchdog::model_selection::WatchdogModelRegistry> = Arc::new(
        crate::watchdog::model_selection::BuiltinWatchdogModelRegistry::new(
            crate::watchdog::register_main::watchdog_config_dirs().as_ref(),
        ),
    );
    let session_registry = Arc::clone(&registry);
    let session_services = Arc::clone(services);
    let turn_services = Arc::clone(services);
    Arc::new(
        crate::watchdog::review::MainWatchdogReview::new(
            registry,
            Arc::new(crate::watchdog::review::AmbientReviewAuth),
            // UW-4 — the REAL model turn (`review.ts:324-358 @v0.68.0`), the child's half of the
            // same binding `register_main` makes for the orchestrator. Previously
            // `NoTurnReviewAgent`, so an armed child's every boundary reported clean.
            Arc::new(crate::watchdog::review::ModelTurnReviewAgent::new(
                cwd.to_path_buf(),
                child_services_fn(&turn_services),
            )),
            cwd.to_path_buf(),
        )
        .with_session_context(child_watchdog_session_context(
            &session_services,
            &session_registry,
        )),
    )
}

/// The child role's [`cyrup_ext::host::HostServices`] getter, over the late-bound slot
/// `NativeExtension::set_host_services` fills. This is what the nested watchdog turn reads
/// `registered_provider` and `session_id` off (pi `ctx.modelRegistry` / `ctx.sessionManager`,
/// `review.ts:276-282 @v0.68.0`), and what `register_main` already hands its own review from the
/// orchestrator side.
fn child_services_fn(
    services: &Arc<std::sync::Mutex<Option<Arc<dyn cyrup_ext::host::HostServices>>>>,
) -> crate::watchdog::register_main::WatchdogServicesFn {
    let services = Arc::clone(services);
    Arc::new(move || {
        services
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    })
}

/// `() => currentContext` for the CHILD role (`register-child.ts:77`) — the live session model and
/// reasoning level, resolved at CALL time through the late-bound capability slot.
///
/// Shared by the child's review ([`child_watchdog_review`]) and its permission arbiter (GAP-1), so
/// the two cannot resolve different models for the same session.
fn child_watchdog_session_context(
    services: &Arc<std::sync::Mutex<Option<Arc<dyn cyrup_ext::host::HostServices>>>>,
    registry: &Arc<dyn crate::watchdog::model_selection::WatchdogModelRegistry>,
) -> crate::watchdog::review::WatchdogSessionContextFn {
    let services = Arc::clone(services);
    let registry = Arc::clone(registry);
    Arc::new(move || {
        let services = services
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        let model = services.current_model().as_deref().and_then(|model| {
            let info = crate::watchdog::register_main::watchdog_model_info(model)?;
            Some(registry.find(&info.provider, &info.id).unwrap_or(info))
        });
        Some(crate::watchdog::review::WatchdogSessionContext {
            model,
            thinking_level: services.thinking_level(),
        })
    })
}

#[cfg(test)]
mod tool_budget_runtime_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use super::*;
    use cyrup_core::ToolCallId;
    use cyrup_ext::native::ExtMode;

    fn budget(json: &str) -> crate::discovery::types::ResolvedToolBudget {
        crate::exec::tool_budget::validate_tool_budget_config(
            Some(&serde_json::from_str(json).expect("valid JSON")),
            "toolBudget",
        )
        .expect("valid budget")
        .expect("some")
    }

    fn ctx() -> HostCtx {
        HostCtx::event(ExtMode::Json, false, PathBuf::from("/tmp"))
    }

    fn call(n: u32, name: &str) -> HostEvent {
        HostEvent::ToolCall {
            call_id: ToolCallId::from(format!("call-{n}")),
            name: name.to_string(),
            input: serde_json::json!({}),
        }
    }

    fn result_of(n: u32, name: &str) -> HostEvent {
        HostEvent::ToolResult {
            call_id: ToolCallId::from(format!("call-{n}")),
            name: name.to_string(),
            input: serde_json::json!({}),
            content: vec![cyrup_core::Content::Text {
                text: "ok".into(),
                text_signature: None,
            }],
            details: None,
            structured_content: None,
            is_error: false,
            usage: None,
            terminate: cyrup_core::TerminateHint::Unspecified,
        }
    }

    /// The USER ACTION end to end, as a full interleaved SEQUENCE (not one block in isolation): an
    /// agent declares `toolBudget: {"hard": 2, "soft": 1}`, the parent encodes it into the child's
    /// env, the child builds its runtime FROM that env, and then the child runs five tool calls.
    /// Call 1 earns the soft nudge on its result; calls 3+ are hard-blocked.
    #[tokio::test]
    async fn a_budget_shipped_in_the_env_nudges_once_then_blocks_every_later_browsing_call() {
        let encoded = crate::exec::tool_budget::encode_tool_budget_env(Some(&budget(
            "{\"hard\": 2, \"soft\": 1}",
        )))
        .expect("encodes");
        let ext = prompt_runtime_extension_from(&|key| {
            if key == crate::exec::tool_budget::TOOL_BUDGET_ENV {
                Some(encoded.clone())
            } else {
                None
            }
        })
        .expect("a valid budget decodes")
        .expect("a budget alone is enough to build the child runtime");

        let ctx = ctx();
        let mut nudges = Vec::new();
        let mut blocked = Vec::new();
        for n in 1..=5u32 {
            match ext.on_event(&call(n, "read"), &ctx).await {
                HookOutcome::Block { reason, .. } => blocked.push((n, reason.unwrap_or_default())),
                HookOutcome::Noop => {}
                other => panic!("unexpected tool_call outcome at {n}: {other:?}"),
            }
            if let HookOutcome::Mutate(EventPatch::ToolResult { content, .. }) =
                ext.on_event(&result_of(n, "read"), &ctx).await
                && let Some(content) = content
                && let Some(cyrup_core::Content::Text { text, .. }) = content.last()
            {
                nudges.push((n, text.clone()));
            }
        }

        assert_eq!(
            nudges.len(),
            1,
            "the soft nudge fires exactly once: {nudges:?}"
        );
        assert_eq!(
            nudges[0].0, 1,
            "it rides the result of the call that crossed soft"
        );
        assert!(
            nudges[0]
                .1
                .starts_with("Tool budget soft limit reached after 1 tool call (soft 1, hard 2)."),
            "nudge text: {}",
            nudges[0].1
        );
        assert_eq!(
            blocked.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            vec![3, 4, 5],
            "calls 1 and 2 are within the hard budget; every later one is refused"
        );
        assert!(
            blocked[0]
                .1
                .starts_with("Tool budget hard limit reached after 3 tool calls (hard 2). The 'read' tool is blocked"),
            "block reason: {}",
            blocked[0].1
        );
    }

    /// The default block list is pi's browsing tools only — an over-budget child can still `bash`
    /// and `write` its way to a finished answer.
    #[tokio::test]
    async fn an_over_budget_child_can_still_use_a_non_blocked_tool() {
        let ext = SubagentPromptRuntime::from_parts(None, None, false)
            .with_tool_budget(Some(budget("{\"hard\": 1}")));
        let ctx = ctx();
        assert!(matches!(
            ext.on_event(&call(1, "read"), &ctx).await,
            HookOutcome::Noop
        ));
        assert!(matches!(
            ext.on_event(&call(2, "bash"), &ctx).await,
            HookOutcome::Noop
        ));
        assert!(matches!(
            ext.on_event(&call(3, "read"), &ctx).await,
            HookOutcome::Block { .. }
        ));
    }

    /// CFG-067 / pi `subagent-prompt-runtime.ts:693` @v0.64.0: `decodeToolBudgetEnv(env, {
    /// allowZero: env[TOOL_BUDGET_ZERO_AUTH_ENV] === "1" })`. THE USER ACTION end to end: the
    /// parent ships `{"hard": 0}` — "this child may make no browsing calls at all" — and the
    /// authorisation flag; the child's very first `read` is refused. Without the flag the same
    /// payload is a decode error, and since CFG-080 that error REFUSES the runtime instead of
    /// dropping the budget — the unauthorised half is pinned by
    /// [`an_unauthorised_zero_budget_refuses_the_runtime_instead_of_running_unbudgeted`].
    #[tokio::test]
    async fn a_zero_budget_is_honoured_only_with_the_parents_authorisation() {
        let encoded = "{\"hard\":0}".to_string();
        let authorised = prompt_runtime_extension_from(&move |key| {
            if key == crate::exec::tool_budget::TOOL_BUDGET_ENV {
                Some(encoded.clone())
            } else if key == crate::exec::tool_budget::TOOL_BUDGET_ZERO_AUTH_ENV {
                Some("1".to_string())
            } else {
                None
            }
        })
        .expect("an authorised zero budget decodes")
        .expect("an authorised zero budget builds the child runtime");
        let ctx = ctx();
        match authorised.on_event(&call(1, "read"), &ctx).await {
            HookOutcome::Block { reason, .. } => assert!(
                reason
                    .unwrap_or_default()
                    .starts_with("Tool budget hard limit reached after 1 tool call (hard 0)."),
            ),
            other => panic!("the first browsing call must be refused under hard 0: {other:?}"),
        }
    }

    /// CFG-080 — THE USER ACTION: a `{"hard":0}` budget reaches the child WITHOUT the parent's
    /// `CYRUP_SUBAGENT_TOOL_BUDGET_ZERO_AUTH=1`, i.e. the exact payload that authorisation exists
    /// to gate. pi's `decodeToolBudgetEnv` throws that validation message out of
    /// `registerSubagentPromptRuntime` (`subagent-prompt-runtime.ts:693`, `tool-budget.ts:74-80`
    /// @v0.64.0) and its loader discards every registration the factory made
    /// (`pi/packages/coding-agent/src/core/extensions/loader.ts:545-587` @v0.84.4), so the child
    /// can never run with the budget silently removed. Before CFG-080 this resolver logged a
    /// `tracing::warn!` and returned a runtime with `tool_budget: None` — the child ran with
    /// UNLIMITED tool calls, the fail-OPEN inverse of upstream. Every decode failure is refused
    /// the same way, matching upstream's single `throw`.
    #[test]
    fn an_unauthorised_zero_budget_refuses_the_runtime_instead_of_running_unbudgeted() {
        let refused = |payload: &str, expected: &str| {
            let value = payload.to_string();
            let Err(error) = prompt_runtime_from_env(&move |key| {
                (key == crate::exec::tool_budget::TOOL_BUDGET_ENV).then(|| value.clone())
            }) else {
                panic!("an undecodable tool budget must refuse the runtime: {payload:?}");
            };
            assert!(
                error.contains(expected),
                "expected {expected:?} in {error:?}"
            );
        };

        // pi's own message, with `minimumHard` at its default 1 because the authorisation is
        // absent (`tool-budget.ts:20-24`).
        refused(
            "{\"hard\":0}",
            "CYRUP_SUBAGENT_TOOL_BUDGET.hard must be an integer >= 1.",
        );
        // The same refusal for a payload that is not even JSON — pi's `JSON.parse` throws from
        // the same call.
        refused("not json", "is not valid JSON");
        // And for a semantically invalid one.
        refused(
            "{\"hard\":2,\"soft\":5}",
            "CYRUP_SUBAGENT_TOOL_BUDGET.soft must be <= CYRUP_SUBAGENT_TOOL_BUDGET.hard.",
        );

        // The authorised payload is NOT refused — the gate is what separates them.
        assert!(
            prompt_runtime_from_env(&|key| match key {
                k if k == crate::exec::tool_budget::TOOL_BUDGET_ENV =>
                    Some("{\"hard\":0}".to_string()),
                k if k == crate::exec::tool_budget::TOOL_BUDGET_ZERO_AUTH_ENV =>
                    Some("1".to_string()),
                _ => None,
            })
            .expect("an authorised zero budget decodes")
            .is_some_and(|runtime| !runtime.is_inert()),
            "the authorised zero budget still builds an armed child runtime"
        );
    }

    /// No budget in the env => no `tool_call` subscription and no interference at all.
    #[tokio::test]
    async fn a_child_with_no_budget_never_blocks_a_tool() {
        let ext = SubagentPromptRuntime::from_parts(None, None, false).with_tool_budget(None);
        let ctx = ctx();
        for n in 1..=10u32 {
            assert!(matches!(
                ext.on_event(&call(n, "read"), &ctx).await,
                HookOutcome::Noop
            ));
        }
        assert!(
            prompt_runtime_extension_from(&|_| None)
                .expect("no tool budget in this env, so the runtime always builds")
                .is_none()
        );
    }
}

/// pi `registerPermissionGate` (`subagent-prompt-runtime.ts:281-305`, installed at `:475`) driven
/// through the REAL extension surface: the env resolver builds it, `init` subscribes `tool_call`,
/// and `on_event` decides.
#[cfg(test)]
mod permission_gate_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use super::*;
    use crate::watchdog::permission_arbiter::{PERMISSION_AUDIT_PATH_ENV, PERMISSION_POLICY_ENV};
    use cyrup_core::ToolCallId;
    use cyrup_ext::native::ExtMode;

    fn ctx() -> HostCtx {
        HostCtx::event(ExtMode::Json, false, PathBuf::from("/tmp"))
    }

    fn call(name: &str) -> HostEvent {
        HostEvent::ToolCall {
            call_id: ToolCallId::from("call-1"),
            name: name.to_string(),
            input: serde_json::json!({ "path": "a.rs", "apiKey": "SK-ABCDEFGHIJ" }),
        }
    }

    fn env_extension(policy: &str, audit: Option<&str>) -> Arc<dyn NativeExtension> {
        let policy = policy.to_string();
        let audit = audit.map(str::to_string);
        prompt_runtime_extension_from(&move |key| match key {
            PERMISSION_POLICY_ENV => Some(policy.clone()),
            PERMISSION_AUDIT_PATH_ENV => audit.clone(),
            _ => None,
        })
        .expect("no tool budget in this env, so the runtime always builds")
        .expect("a policy alone arms the child runtime")
    }

    /// The USER ACTION end to end: a parent ships `{"write":"deny","read":"allow"}` in the child's
    /// env, and the child refuses `write` while `read` passes — through `on_event`, not through a
    /// direct call to the gate.
    #[tokio::test]
    async fn a_policy_in_the_env_blocks_the_denied_tool_and_passes_the_allowed_one() {
        let ext = env_extension("{\"write\":\"deny\",\"read\":\"allow\"}", None);
        let mut api = InitApi::new();
        ext.init(&mut api).await.expect("init");
        assert!(
            api.subscriptions().contains(EventKind::ToolCall),
            "the gate must subscribe tool_call or it is never consulted"
        );

        let ctx = ctx();
        let HookOutcome::Block { reason, .. } = ext.on_event(&call("write"), &ctx).await else {
            panic!("a denied tool must be blocked");
        };
        assert_eq!(
            reason.as_deref(),
            Some("Blocked by pi-subagents permission rule: 'write' is denied.")
        );
        assert!(matches!(
            ext.on_event(&call("read"), &ctx).await,
            HookOutcome::Noop
        ));
    }

    /// The `ask` tier with the child watchdog DISABLED — which is what this env is, because
    /// `env_extension` ships no `CHILD_WATCHDOG_CONFIG_ENV`.
    ///
    /// Production binds the real `ModelTurnPermissionAgent` here (`prompt_runtime.rs`'s single
    /// `with_permission_gate` call), but the arbiter never reaches it: `request_watchdog_permission`
    /// takes its "the child watchdog is disabled" arm (`permission-arbiter.ts:74 @v0.68.0`) and
    /// denies as `unavailable` BEFORE any agent runs. That is the reason asserted below — not
    /// `malformed`, which is the different arm where a bound model DID run and called no tool
    /// (covered by `watchdog_permission_arbiter_integration`'s
    /// `an_arbiter_turn_that_calls_no_tool_denies_as_malformed`).
    ///
    /// Either way the gate turns it into a BLOCK. Fail-closed is the whole point — a child has no
    /// human to ask.
    #[tokio::test]
    async fn an_ask_tier_tool_fails_closed_and_writes_both_audit_records() {
        let dir = tempfile::tempdir().expect("tempdir");
        let audit = dir.path().join("permission-audit.jsonl");
        let ext = env_extension("{\"write\":\"ask\"}", Some(&audit.display().to_string()));
        let HookOutcome::Block { reason, .. } = ext.on_event(&call("write"), &ctx()).await else {
            panic!("an unanswerable ask must fail closed");
        };
        assert_eq!(
            reason.as_deref(),
            Some(
                "Blocked by pi-subagents permission rule: Watchdog permission arbiter is \
                 unavailable because the child watchdog is disabled."
            )
        );
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&audit)
            .expect("the audit file was written")
            .lines()
            .map(|line| serde_json::from_str(line).expect("json"))
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["type"], serde_json::json!("permission.request"));
        assert_eq!(lines[1]["approved"], serde_json::json!(false));
        // The audited preview is redacted — and `SK-ABCDEFGHIJ` only redacts because the regex is
        // case-insensitive.
        let preview = lines[0]["preview"].as_str().expect("preview");
        assert!(preview.contains("[redacted]"), "{preview}");
        assert!(!preview.contains("ABCDEFGHIJ"), "{preview}");
    }

    /// `permissionDecision` (`permissions.ts:48-51` @v0.68.0): `bash` and the four internal
    /// coordination tools are allowed no matter what the rules say, so a parent cannot strand a
    /// child. The wait tool is named through the const the registration itself uses
    /// ([`crate::extension::wait_tool::WAIT_TOOL_NAME`]), so this end-to-end hook assertion covers
    /// whatever `INTERNAL_TOOLS` actually holds rather than a copy of it.
    #[tokio::test]
    async fn bash_and_the_internal_coordination_tools_are_never_gated() {
        // The rules a parent could still ship for them (validation refuses to record these, but a
        // parent on another version could).
        let ext = env_extension("{\"write\":\"deny\",\"read\":\"deny\"}", None);
        let ctx = ctx();
        for name in [
            "bash",
            "contact_supervisor",
            "intercom",
            crate::extension::wait_tool::WAIT_TOOL_NAME,
            "structured_output",
        ] {
            assert!(
                matches!(ext.on_event(&call(name), &ctx).await, HookOutcome::Noop),
                "{name} must never be gated"
            );
        }
    }

    /// [CYRUP-DELTA] an undecodable policy blocks everything rather than degrading to "no policy".
    #[tokio::test]
    async fn an_invalid_policy_blocks_every_gated_tool_instead_of_failing_open() {
        let ext = env_extension("{\"write\":\"maybe\"}", None);
        let HookOutcome::Block { reason, .. } = ext.on_event(&call("write"), &ctx()).await else {
            panic!("an invalid policy must not fail open");
        };
        let reason = reason.expect("a reason");
        assert!(
            reason.contains("the permission policy is invalid"),
            "{reason}"
        );
        assert!(reason.contains("must be allow, ask, or deny"), "{reason}");
    }

    /// No policy in the env => no gate, no `tool_call` subscription, and — with nothing else set —
    /// no extension at all, exactly as `registerPermissionGate`'s early return (`:286`).
    #[tokio::test]
    async fn a_child_with_no_policy_installs_no_gate() {
        assert!(
            prompt_runtime_extension_from(&|_| None)
                .expect("no tool budget in this env, so the runtime always builds")
                .is_none()
        );
        let runtime = SubagentPromptRuntime::from_parts(None, None, false).with_permission_gate(
            None,
            None,
            None,
            Arc::new(crate::watchdog::permission_arbiter::NoDecisionPermissionAgent),
            None,
        );
        assert!(runtime.permission_gate().is_none());
        assert!(runtime.is_inert());
        let mut api = InitApi::new();
        runtime.init(&mut api).await.expect("init");
        assert!(!api.subscriptions().contains(EventKind::ToolCall));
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

    fn tool(schema: serde_json::Value, path: PathBuf) -> StructuredOutputTool {
        StructuredOutputTool::new(schema, path)
    }

    /// SUBA-049 (review) — a DROPPED `flush` future must not latch the re-entrancy guard.
    ///
    /// Upstream cannot have this bug: its `flush` is a synchronous `(): void` whose body is wrapped
    /// in `try { … } finally { flushing = false; }` (`subagent-prompt-runtime.ts:381-413`). cyrup's
    /// port is `async` and awaits at `consume_steer_requests_from_dir`, at every `acknowledge` and
    /// at the write-back, and it is driven both from the poll task and from the turn-lifecycle event
    /// handlers — so the future genuinely can be dropped mid-body.
    ///
    /// **Red before the fix:** `flush` set `state.flushing = true` before its first `.await` and
    /// cleared it only with a trailing assignment on the fall-through path, reproducing upstream's
    /// `try` but NOT its `finally`. This test parks `flush` at its first await and drops it; pre-fix
    /// `flushing` is still `true` afterwards, the second assertion fails, and — the consequence that
    /// matters — the next flush takes the `disposed || flushing` early return, so the queued request
    /// is never consumed and `remaining_after` stays 1 forever. Post-fix `FlushGuard::drop` clears
    /// the latch and the second flush drains the inbox.
    ///
    /// **Why this builds its own runtime.** `flush`'s first await is
    /// `tokio::fs::read_dir` (`background/control.rs:1021`), which is `asyncify` →
    /// `spawn_blocking(..).await` (tokio `fs/read_dir.rs:31-41`, `fs/mod.rs:312-324`). The blocking
    /// pool is real OS threads under EVERY runtime flavor (`runtime/builder.rs:1676` builds one for
    /// `new_current_thread` too) and `spawn_blocking` dispatches at call time, so awaiting that
    /// `JoinHandle` is a RACE, not a yield point: when the pool thread finishes first the poll
    /// returns `Ready`, and — since `next_entry` is served from `read_dir`'s own 32-entry buffer and
    /// `acknowledge` returns at its `ack_dir: None` guard before any await — the whole body can
    /// complete in one poll, leaving no mid-body drop to test. That is the intermittent this shape
    /// removes: with the pool capped at one thread and that thread occupied,
    /// `BlockingPool::spawn_task` can only QUEUE the read (`runtime/blocking/pool.rs:406-415`), so
    /// the first poll MUST park at the intended await.
    ///
    /// Measured before this shape: 25/25 passes in isolation but 11 failures in 72 runs at 12x
    /// load, every one at the `Poll::Pending` precondition and never at the latch assertion or the
    /// drain — the latch is armed at `FlushGuard` construction, before any await, so no drop point
    /// can strand it. The flake was the scheduler being assumed, not the behaviour under test.
    #[test]
    fn a_dropped_flush_future_does_not_wedge_the_steering_inbox() {
        use std::sync::mpsc;
        use std::task::{Context, Poll, Waker};

        let rt = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("runtime");

        rt.block_on(async {
            let temp = tempfile::tempdir().expect("tempdir");
            let dir = temp.path().join("steer-inbox");
            std::fs::create_dir_all(&dir).expect("create inbox");

            let request = crate::background::control::SteerRequest {
                kind: "steer".to_string(),
                id: "req-1".to_string(),
                ts: 1,
                message: "look at the retry path".to_string(),
                mode: None,
                target_index: None,
                source: None,
            };
            // Written BEFORE the gate goes up: this itself needs the blocking pool
            // (`control.rs:799` → `tokio::fs::create_dir_all`), and it is what forces the pool's
            // single thread into existence.
            crate::background::control::write_steer_request_to_dir(&dir, &request)
                .await
                .expect("write request");

            let inbox = Arc::new(SteeringInbox::new(dir.clone(), None, None, 0));
            // `can_steer` is what the turn-lifecycle events set; without it `flush` returns before
            // the latch is even reached and this test would prove nothing.
            inbox.state.lock().expect("not poisoned").can_steer = true;

            // ---- the gate: occupy the pool's only thread ------------------------------------
            // `spawn_blocking` dispatches at CALL time, so once `started_rx.recv()` has returned
            // the single pool thread is provably inside this closure and every later blocking task
            // is queued, never run.
            let (started_tx, started_rx) = mpsc::channel::<()>();
            let (release_tx, release_rx) = mpsc::channel::<()>();
            let gate = tokio::task::spawn_blocking(move || {
                started_tx.send(()).expect("gate handshake");
                let _ = release_rx.recv();
            });
            started_rx
                .recv()
                .expect("the blocking pool's only thread is occupied");

            {
                let fut = inbox.flush();
                let mut fut = std::pin::pin!(fut);
                let mut cx = Context::from_waker(Waker::noop());
                assert!(
                    matches!(fut.as_mut().poll(&mut cx), Poll::Pending),
                    "with the one-thread blocking pool gated, `flush`'s first await \
                     (`tokio::fs::read_dir` → `asyncify` → `spawn_blocking`) cannot have \
                     completed, so this poll must park mid-body"
                );
                assert!(
                    inbox.state.lock().expect("not poisoned").flushing,
                    "the latch must be held at the drop point, or the test is not testing anything"
                );
            } // `fut` dropped here, mid-body, parked at `read_dir`.

            assert!(
                !inbox.state.lock().expect("not poisoned").flushing,
                "a dropped flush must release the re-entrancy latch (pi's `finally`)"
            );

            // Reopen the gate. The `read_dir` task the dropped future left queued runs first and is
            // inert: it only opens the directory and buffers entries — removal happens later, at
            // `control.rs:1042`, which that future never reached.
            drop(release_tx);
            gate.await.expect("gate task");

            // The consequence: a later flush still drains the inbox. No services are bound, so each
            // request is acknowledged `failed` and consumed rather than injected — either way it
            // must LEAVE the directory, which a wedged latch would prevent.
            inbox.flush().await;
            let remaining_after = std::fs::read_dir(&dir)
                .expect("read inbox")
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
                .count();
            assert_eq!(
                remaining_after, 0,
                "the request must be consumed by the flush that follows a dropped one"
            );
        });
    }

    fn ctx() -> HostCtx {
        HostCtx::event(
            cyrup_ext::native::ExtMode::Json,
            false,
            PathBuf::from("/tmp"),
        )
    }

    /// SUBA-219 — a [`cyrup_ext::host::HostServices`] double whose mirrored prompt follows
    /// `set_active_tools` the way the live session's does: applying the tool set rebuilds the base
    /// prompt, and `system_prompt()` reads the rebuilt one back.
    struct RebuildingHost {
        /// What `system_prompt()` returns now.
        prompt: std::sync::Mutex<String>,
        /// What it returns once `set_active_tools` has been called.
        rebuilt: String,
        applied: std::sync::Mutex<Vec<Vec<String>>>,
    }
    impl cyrup_ext::host::HostServices for RebuildingHost {
        fn system_prompt(&self) -> Option<String> {
            Some(self.prompt.lock().unwrap().clone())
        }
        fn set_active_tools(&self, tools: &[String]) {
            self.applied.lock().unwrap().push(tools.to_vec());
            *self.prompt.lock().unwrap() = self.rebuilt.clone();
        }
    }

    /// A placed child (SUBA-100) whose remote agent declares `read` and `bash`.
    fn placed_runtime(host: Arc<RebuildingHost>) -> SubagentPromptRuntime {
        let dir = tempfile::tempdir().expect("tempdir");
        let runtime = SubagentPromptRuntime::new(
            serde_json::json!({ "type": "object" }),
            dir.path().join("out.json"),
        )
        .with_placed_resources(Some(
            crate::placement::remote_resources::ResolvedRemoteResources {
                agent: "remote-worker".to_string(),
                skills: Vec::new(),
                tools: Some(vec!["read".to_string(), "bash".to_string()]),
                system_prompt: "REMOTE AGENT PROMPT".to_string(),
                inherit_project_context: true,
                inherit_global_context: true,
                inherit_skills: true,
            },
        ));
        cyrup_ext::NativeExtension::set_host_services(&runtime, host);
        runtime
    }

    async fn placed_prompt(runtime: &SubagentPromptRuntime, handed: &str) -> String {
        match runtime
            .on_event(
                &HostEvent::BeforeAgentStart {
                    prompt: "task".to_string(),
                    images: serde_json::Value::Null,
                    system_prompt: handed.to_string(),
                    options: serde_json::Value::Null,
                    injected: Vec::new(),
                },
                &ctx(),
            )
            .await
        {
            HookOutcome::Mutate(EventPatch::SystemPromptAndInject {
                system: Some(system),
                ..
            }) => system,
            other => panic!("a placed child replaces its prompt: {other:?}"),
        }
    }

    /// SUBA-219 — the prompt a placed child returns describes the tools it has just set. The
    /// handler is handed the base built for the tools active before, applying the remote agent's
    /// tools rebuilds the base, and the replacement the handler returns wins over that rebuild, so a
    /// replacement derived from the handed text told the model about tools it no longer had.
    #[tokio::test]
    async fn a_placed_childs_prompt_is_derived_from_the_prompt_of_the_tools_it_set() {
        let stale = "STALE BASE: tools read, grep";
        let host = Arc::new(RebuildingHost {
            prompt: std::sync::Mutex::new(stale.to_string()),
            rebuilt: "REBUILT BASE: tools read, bash".to_string(),
            applied: std::sync::Mutex::new(Vec::new()),
        });
        let runtime = placed_runtime(host.clone());

        let prompt = placed_prompt(&runtime, stale).await;

        assert_eq!(
            *host.applied.lock().unwrap(),
            [vec!["read".to_string(), "bash".to_string()]],
            "the remote agent's tools were applied"
        );
        assert!(
            prompt.contains("REBUILT BASE: tools read, bash"),
            "{prompt}"
        );
        assert!(!prompt.contains("STALE BASE"), "{prompt}");
        assert!(
            prompt.contains("<active_agent name=\"remote-worker\"/>")
                && prompt.ends_with("REMOTE AGENT PROMPT"),
            "the remote agent's own prompt still follows: {prompt}"
        );
    }

    /// SUBA-219 — another handler ahead of this one may have edited the prompt; reading the rebuilt
    /// base back would drop that edit, so then the prompt it was handed is the one derived from.
    #[tokio::test]
    async fn a_prompt_an_earlier_handler_changed_is_kept_by_a_placed_child() {
        let host = Arc::new(RebuildingHost {
            prompt: std::sync::Mutex::new("BASE".to_string()),
            rebuilt: "REBUILT BASE".to_string(),
            applied: std::sync::Mutex::new(Vec::new()),
        });
        let runtime = placed_runtime(host.clone());

        let prompt = placed_prompt(&runtime, "BASE EDITED BY ANOTHER HANDLER").await;

        assert!(
            prompt.contains("BASE EDITED BY ANOTHER HANDLER"),
            "{prompt}"
        );
        assert!(!prompt.contains("REBUILT BASE"), "{prompt}");
    }

    /// SUBA-045 — a [`cyrup_ext::host::HostServices`] double that answers only `all_tool_names`,
    /// which is pi's `pi.getAllTools()`. Every other capability keeps the trait's default.
    struct RegistryHost(Option<Vec<String>>);
    impl cyrup_ext::host::HostServices for RegistryHost {
        fn all_tool_names(&self) -> Option<Vec<String>> {
            self.0.clone()
        }
    }

    /// A [`RegistryHost`] that also records every `control` op — the seam the `agent_start`
    /// refusal aborts the run through.
    struct AbortRecordingHost {
        registry: Vec<String>,
        aborts: std::sync::atomic::AtomicUsize,
    }
    impl cyrup_ext::host::HostServices for AbortRecordingHost {
        fn all_tool_names(&self) -> Option<Vec<String>> {
            Some(self.registry.clone())
        }
        fn control(&self, op: cyrup_ext::host::ControlOp) -> Result<(), String> {
            if matches!(op, cyrup_ext::host::ControlOp::Abort) {
                self.aborts
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(())
        }
    }

    /// pi `agent_start` → `throw new Error(formatChildToolDiagnostic(diagnostic))` (#1356,
    /// `subagent-prompt-runtime.ts:496-501` @v0.71.0): a child whose REAL registry lacks a
    /// required tool — here the `bash`/`edit` of a fork host whose builtin menu differs, which the
    /// deleted v0.43.0 floor used to wave through — refuses its run from `agent_start`. A healthy
    /// registry is not aborted.
    #[tokio::test]
    async fn agent_start_aborts_the_run_when_the_real_registry_lacks_a_required_tool() {
        use crate::exec::tool_availability as ta;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = ta::tool_diagnostic_path_in(dir.path());
        let path_string = path.display().to_string();
        let env = move |key: &str| -> Option<String> {
            match key {
                k if k == ta::CHILD_TOOL_DIAGNOSTIC_PATH_ENV => Some(path_string.clone()),
                k if k == crate::native_supervisor::ENV_REQUIRED_CHILD_TOOLS => {
                    Some(r#"["read","bash","edit"]"#.to_string())
                }
                k if k == crate::spawn::intercom_target::ENV_CHILD_AGENT => {
                    Some("worker".to_string())
                }
                _ => None,
            }
        };
        for (registry, expected_aborts) in [
            (vec!["read".to_string()], 1),
            (
                vec!["read".to_string(), "bash".to_string(), "edit".to_string()],
                0,
            ),
        ] {
            let host = Arc::new(AbortRecordingHost {
                registry,
                aborts: std::sync::atomic::AtomicUsize::new(0),
            });
            let runtime =
                SubagentPromptRuntime::from_parts(None, None, false).with_tool_diagnostic(&env);
            runtime.set_host_services(host.clone());
            runtime
                .on_event(
                    &HostEvent::AgentStart,
                    &HostCtx::event(cyrup_ext::native::ExtMode::Json, false, PathBuf::from(".")),
                )
                .await;
            assert_eq!(
                host.aborts.load(std::sync::atomic::Ordering::SeqCst),
                expected_aborts
            );
            if expected_aborts == 1 {
                let reported = ta::read_child_tool_diagnostic_error(Some(&path))
                    .expect("the refusal is recorded for the parent");
                assert!(
                    reported.starts_with(
                        "Agent 'worker' requested unavailable child tools: bash, edit."
                    ),
                    "{reported}"
                );
            } else {
                assert!(!path.exists(), "a healthy child leaves no diagnostic");
            }
        }
    }

    /// SUBA-045 — the whole child-side hop: the parent's two env vars arm the diagnostic, an
    /// `agent_start` diffs the required list against the LIVE registry, and the file is written
    /// only when something is genuinely absent.
    ///
    /// The three legs are ordered so none can pass vacuously: the missing leg proves the file
    /// appears, the present leg then proves the SAME path is cleaned up (the stale-file case), and
    /// the un-armed leg proves the whole thing stays off without the env pair.
    #[tokio::test]
    async fn agent_start_writes_the_tool_diagnostic_only_for_a_genuinely_missing_tool() {
        use crate::exec::tool_availability as ta;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = ta::tool_diagnostic_path_in(dir.path());
        let path_string = path.display().to_string();

        let env = |armed: bool| {
            let path_string = path_string.clone();
            move |key: &str| -> Option<String> {
                match key {
                    k if k == ta::CHILD_TOOL_DIAGNOSTIC_PATH_ENV && armed => {
                        Some(path_string.clone())
                    }
                    k if k == crate::native_supervisor::ENV_REQUIRED_CHILD_TOOLS => {
                        Some(r#"["read","mcp__srv__gone"]"#.to_string())
                    }
                    k if k == crate::spawn::intercom_target::ENV_CHILD_AGENT => {
                        Some("researcher".to_string())
                    }
                    k if k == ta::MCP_DIRECT_CHILD_TOOLS_ENV => {
                        Some(r#"["mcp__srv__gone"]"#.to_string())
                    }
                    _ => None,
                }
            }
        };

        async fn fire(env: &dyn Fn(&str) -> Option<String>, registry: Option<Vec<String>>) {
            let runtime =
                SubagentPromptRuntime::from_parts(None, None, false).with_tool_diagnostic(env);
            runtime.set_host_services(Arc::new(RegistryHost(registry)));
            runtime
                .on_event(
                    &HostEvent::AgentStart,
                    &HostCtx::event(cyrup_ext::native::ExtMode::Json, false, PathBuf::from(".")),
                )
                .await;
        }

        // (1) The MCP tool the host never registered: the file lands, names it, and says so.
        fire(&env(true), Some(vec!["read".to_string()])).await;
        let reported = ta::read_child_tool_diagnostic_error(Some(&path))
            .expect("a missing tool must produce a reportable diagnostic");
        assert!(
            reported.starts_with(
                "Agent 'researcher' requested unavailable child tools: mcp__srv__gone."
            ),
            "{reported}"
        );
        assert!(
            reported.contains(
                "Resolved MCP direct tools missing from the child registry: mcp__srv__gone."
            ),
            "the MCP-direct half must be attributed, not folded into the generic line: {reported}"
        );

        // (2) Same path, everything present now — upstream's `rmSync(..., { force: true })`.
        fire(
            &env(true),
            Some(vec!["read".to_string(), "mcp__srv__gone".to_string()]),
        )
        .await;
        assert!(
            !path.exists(),
            "a healthy child must leave NO diagnostic behind, or the next attempt inherits it"
        );

        // (3) Un-armed (the parent wrote no diagnostic path): nothing is written at all, even
        //     though the required list and an empty-ish registry would otherwise report `read` and
        //     `mcp__srv__gone` as missing.
        fire(&env(false), Some(Vec::new())).await;
        assert!(
            !path.exists(),
            "the handshake must stay off without its path env"
        );
    }

    /// SUBA-045 — a backend that cannot answer `all_tool_names` (no live session bound) is "no
    /// snapshot", not "no tools". Writing a diagnostic here would report EVERY required tool as
    /// missing, which is the loudest possible way to be wrong.
    #[tokio::test]
    async fn an_unanswerable_registry_writes_no_diagnostic_at_all() {
        use crate::exec::tool_availability as ta;
        let dir = tempfile::tempdir().expect("tempdir");
        let path = ta::tool_diagnostic_path_in(dir.path());
        let path_string = path.display().to_string();
        let env = move |key: &str| -> Option<String> {
            if key == ta::CHILD_TOOL_DIAGNOSTIC_PATH_ENV {
                Some(path_string.clone())
            } else if key == crate::native_supervisor::ENV_REQUIRED_CHILD_TOOLS {
                Some(r#"["read"]"#.to_string())
            } else {
                None
            }
        };
        let runtime =
            SubagentPromptRuntime::from_parts(None, None, false).with_tool_diagnostic(&env);
        runtime.set_host_services(Arc::new(RegistryHost(None)));
        runtime
            .on_event(
                &HostEvent::AgentStart,
                &HostCtx::event(cyrup_ext::native::ExtMode::Json, false, PathBuf::from(".")),
            )
            .await;
        assert!(!path.exists());
    }

    /// pi nests the caller's schema under `value` rather than exposing it at the top level
    /// (`subagent-prompt-runtime.ts:283-288`), so the model is constrained by the REAL schema.
    #[test]
    fn parameters_nest_the_callers_schema_under_value() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "verdict": { "type": "string" } },
            "required": ["verdict"],
        });
        let t = tool(schema.clone(), PathBuf::from("/tmp/unused.json"));
        let params = t.parameters();

        assert_eq!(params["properties"]["value"], schema);
        assert_eq!(params["required"], serde_json::json!(["value"]));
        assert_eq!(params["additionalProperties"], serde_json::json!(false));
    }

    // ---- G81: `$ref` rewrite (pi `rewriteLocalJsonPointerRefs`, structured-output.ts:23-69) ----

    /// A recursive `$defs` schema is the shape that breaks: nesting it under `value` moves every
    /// definition one level deeper, so `#/$defs/Node` and `#` both stop resolving. Both forms must
    /// be repointed at the wrapper-relative location.
    #[test]
    fn local_json_pointer_refs_are_repointed_under_the_value_wrapper() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": { "root": { "$ref": "#/$defs/Node" } },
            "required": ["root"],
            "$defs": {
                "Node": {
                    "type": "object",
                    "properties": {
                        "children": { "type": "array", "items": { "$ref": "#/$defs/Node" } },
                        "whole": { "$ref": "#" },
                    },
                },
            },
        });
        let t = tool(schema, PathBuf::from("/tmp/unused.json"));
        let value = &t.parameters()["properties"]["value"];

        assert_eq!(
            value["properties"]["root"]["$ref"],
            serde_json::json!("#/properties/value/$defs/Node"),
            "a `#/`-rooted pointer gains the wrapper prefix"
        );
        assert_eq!(
            value["$defs"]["Node"]["properties"]["children"]["items"]["$ref"],
            serde_json::json!("#/properties/value/$defs/Node"),
            "the walk descends through `$defs` and single-schema `items`"
        );
        assert_eq!(
            value["$defs"]["Node"]["properties"]["whole"]["$ref"],
            serde_json::json!("#/properties/value"),
            "the whole-document pointer `#` becomes the wrapper pointer itself"
        );
    }

    /// Every keyword family pi walks (`SCHEMA_ARRAY_KEYWORDS`, `SCHEMA_SINGLE_KEYWORDS`, the
    /// tuple form of `items`, and the draft-07 `dependencies` union) must be descended into — and
    /// a `dependencies` ARRAY value is a property-name list, not a schema, so it stays verbatim.
    #[test]
    fn every_schema_keyword_family_is_walked() {
        let schema = serde_json::json!({
            "anyOf": [{ "$ref": "#/$defs/A" }],
            "items": [{ "$ref": "#/$defs/A" }, { "$ref": "#" }],
            "additionalProperties": { "$ref": "#/$defs/A" },
            "not": { "$ref": "#/$defs/A" },
            "dependencies": {
                "names": ["alpha", "beta"],
                "shape": { "$ref": "#/$defs/A" },
            },
            "$defs": { "A": { "type": "string" } },
        });
        let t = tool(schema, PathBuf::from("/tmp/unused.json"));
        let value = &t.parameters()["properties"]["value"];

        let expected = serde_json::json!("#/properties/value/$defs/A");
        assert_eq!(value["anyOf"][0]["$ref"], expected);
        assert_eq!(value["items"][0]["$ref"], expected);
        assert_eq!(
            value["items"][1]["$ref"],
            serde_json::json!("#/properties/value")
        );
        assert_eq!(value["additionalProperties"]["$ref"], expected);
        assert_eq!(value["not"]["$ref"], expected);
        assert_eq!(value["dependencies"]["shape"]["$ref"], expected);
        assert_eq!(
            value["dependencies"]["names"],
            serde_json::json!(["alpha", "beta"]),
            "a `dependencies` array is a property-name list, never a subschema"
        );
    }

    /// ALL THREE pointer-bearing keywords are rewritten, not just `$ref` (pi
    /// `structured-output.ts:29`: `for (const keyword of ["$ref", "$dynamicRef", "$recursiveRef"])`).
    ///
    /// `$dynamicRef` (2020-12) and `$recursiveRef` (2019-09) are the recursive-schema keywords, and
    /// they carry exactly the same `#`-relative pointers as `$ref` — so nesting the caller's schema
    /// under `value` invalidates them in exactly the same way. A schema using either one is a
    /// recursive schema by construction, which is precisely the case that breaks loudest: the
    /// pointer resolves against the wrapper, finds no `$defs`, and the whole tool definition is
    /// rejected by a strict validator.
    ///
    /// Both `#`-relative FORMS are asserted per keyword — the bare whole-document `#` and the
    /// `#/`-rooted path — because the two are separate branches of the rewrite.
    #[test]
    fn dynamic_and_recursive_refs_are_repointed_exactly_like_plain_refs() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "viaRef":          { "$ref": "#/$defs/Node" },
                "viaDynamic":      { "$dynamicRef": "#/$defs/Node" },
                "viaRecursive":    { "$recursiveRef": "#/$defs/Node" },
                "wholeDynamic":    { "$dynamicRef": "#" },
                "wholeRecursive":  { "$recursiveRef": "#" },
            },
            "$defs": { "Node": { "type": "object", "$dynamicAnchor": "node" } },
        });
        let t = tool(schema, PathBuf::from("/tmp/unused.json"));
        let value = &t.parameters()["properties"]["value"];

        let rooted = serde_json::json!("#/properties/value/$defs/Node");
        assert_eq!(
            value["properties"]["viaRef"]["$ref"], rooted,
            "`$ref` is the keyword already covered — it anchors the comparison"
        );
        assert_eq!(
            value["properties"]["viaDynamic"]["$dynamicRef"], rooted,
            "`$dynamicRef` carries the same `#/`-rooted pointer and must gain the same prefix"
        );
        assert_eq!(
            value["properties"]["viaRecursive"]["$recursiveRef"], rooted,
            "`$recursiveRef` likewise"
        );

        let whole = serde_json::json!("#/properties/value");
        assert_eq!(
            value["properties"]["wholeDynamic"]["$dynamicRef"], whole,
            "the bare whole-document form is a separate branch, and applies to `$dynamicRef` too"
        );
        assert_eq!(
            value["properties"]["wholeRecursive"]["$recursiveRef"], whole,
            "and to `$recursiveRef`"
        );
    }

    /// The `$id` resource guard applies to all three keywords too — a `$dynamicRef` beneath an
    /// `$id`-bearing subschema resolves against THAT resource, so rewriting it would break a schema
    /// that was already correct. This is the mirror of the rewrite above: proving `$dynamicRef` is
    /// rewritten is only half the behaviour if it is rewritten unconditionally.
    #[test]
    fn dynamic_and_recursive_refs_under_their_own_id_are_left_alone() {
        let schema = serde_json::json!({
            "properties": {
                "embedded": {
                    "$id": "https://example.test/inner.json",
                    "$dynamicRef": "#/$defs/B",
                    "properties": { "deep": { "$recursiveRef": "#" } },
                    "$defs": { "B": { "type": "number" } },
                },
            },
        });
        let t = tool(schema, PathBuf::from("/tmp/unused.json"));
        let value = &t.parameters()["properties"]["value"];

        assert_eq!(
            value["properties"]["embedded"]["$dynamicRef"],
            serde_json::json!("#/$defs/B"),
            "the `$id`-bearing node keeps its own resource-relative `$dynamicRef`"
        );
        assert_eq!(
            value["properties"]["embedded"]["properties"]["deep"]["$recursiveRef"],
            serde_json::json!("#"),
            "and its descendants keep theirs"
        );
    }

    /// pi's `sharesWrapperResource` guard: a subschema with its own `$id` is a NEW schema
    /// resource, so its `#`-relative pointers already resolve against itself — rewriting them
    /// would break a schema that was correct.
    #[test]
    fn a_subschema_with_its_own_id_and_its_descendants_are_left_alone() {
        let schema = serde_json::json!({
            "properties": {
                "outer": { "$ref": "#/$defs/A" },
                "embedded": {
                    "$id": "https://example.test/inner.json",
                    "$ref": "#/$defs/B",
                    "properties": { "deep": { "$ref": "#/$defs/B" } },
                    "$defs": { "B": { "type": "number" } },
                },
            },
            "$defs": { "A": { "type": "string" } },
        });
        let t = tool(schema, PathBuf::from("/tmp/unused.json"));
        let value = &t.parameters()["properties"]["value"];

        assert_eq!(
            value["properties"]["outer"]["$ref"],
            serde_json::json!("#/properties/value/$defs/A"),
            "the wrapper resource is still rewritten"
        );
        assert_eq!(
            value["properties"]["embedded"]["$ref"],
            serde_json::json!("#/$defs/B"),
            "the `$id`-bearing node keeps its own resource-relative pointer"
        );
        assert_eq!(
            value["properties"]["embedded"]["properties"]["deep"]["$ref"],
            serde_json::json!("#/$defs/B"),
            "and so does everything beneath it"
        );
    }

    /// The rewrite is for the ADVERTISED parameters only. Validation of a submitted value runs
    /// against the caller's RAW schema, whose pointers resolve against its own root — so a
    /// `$ref`-bearing schema still accepts a conforming value and still rejects a bad one.
    #[tokio::test]
    async fn validation_still_uses_the_unrewritten_schema() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("output.json");
        let t = tool(
            serde_json::json!({
                "type": "object",
                "properties": { "node": { "$ref": "#/$defs/Node" } },
                "required": ["node"],
                "$defs": {
                    "Node": {
                        "type": "object",
                        "properties": { "label": { "type": "string" } },
                        "required": ["label"],
                    },
                },
            }),
            out.clone(),
        );

        let ok = t
            .execute(
                ToolCallId::from("call-ref-ok"),
                serde_json::json!({ "value": { "node": { "label": "leaf" } } }),
                CancelToken::new(),
                Box::new(|_| {}),
            )
            .await
            .expect("a value conforming to the `$ref`-ed definition is captured");
        assert!(ok.terminate.requested());
        assert!(out.exists(), "the captured value is written for the parent");
    }

    #[tokio::test]
    async fn a_valid_value_is_captured_and_terminates_the_step() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("nested").join("output.json");
        let t = tool(
            serde_json::json!({
                "type": "object",
                "properties": { "verdict": { "type": "string" } },
                "required": ["verdict"],
            }),
            out.clone(),
        );

        let result = t
            .execute(
                ToolCallId::from("call-1"),
                serde_json::json!({ "value": { "verdict": "ship it" } }),
                CancelToken::new(),
                Box::new(|_| {}),
            )
            .await
            .expect("a schema-conforming value is captured");

        assert!(
            result.terminate.requested(),
            "capturing the value terminates the step"
        );
        // The parent reads this file back; the nested dir must have been created for it.
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&out).unwrap()).unwrap();
        assert_eq!(written, serde_json::json!({ "verdict": "ship it" }));
    }

    /// An invalid value must NOT write the capture file. If it did, the parent's read-back would
    /// surface a value that never passed validation instead of pi's "missing" hard failure.
    #[tokio::test]
    async fn an_invalid_value_errors_without_writing_the_capture_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("output.json");
        let t = tool(
            serde_json::json!({
                "type": "object",
                "properties": { "verdict": { "type": "string" } },
                "required": ["verdict"],
            }),
            out.clone(),
        );

        let err = t
            .execute(
                ToolCallId::from("call-1"),
                serde_json::json!({ "value": { "wrong": 1 } }),
                CancelToken::new(),
                Box::new(|_| {}),
            )
            .await
            .expect_err("a value missing a required property must be refused");

        assert!(
            format!("{err}").contains("Structured output validation failed"),
            "pi's exact wording, got: {err}"
        );
        assert!(
            !out.exists(),
            "an invalid value must leave NO capture file — the parent must still see 'missing'"
        );
    }

    /// A process that is not a subagent child at all — no structured vars, none of the three child
    /// flags — must build NOTHING. This is every top-level `cyrup` session.
    #[test]
    fn a_non_child_process_builds_no_runtime_at_all() {
        assert!(
            prompt_runtime_extension_from(&|_| None)
                .expect("no tool budget in this env, so the runtime always builds")
                .is_none(),
            "an empty environment must not attach the child runtime"
        );
    }

    /// The rewrite half is independent of the structured-output half: a plain child (no declared
    /// schema) still gets the runtime, because it still needs its prompt and context shaped.
    #[test]
    fn the_inherit_flags_alone_build_the_runtime() {
        let env = |key: &str| match key {
            INHERIT_PROJECT_CONTEXT_ENV => Some("0".to_string()),
            INHERIT_SKILLS_ENV => Some("1".to_string()),
            FANOUT_CHILD_ENV => Some("0".to_string()),
            _ => None,
        };
        assert!(
            prompt_runtime_extension_from(&env)
                .expect("no tool budget in this env, so the runtime always builds")
                .is_some(),
            "a child with inherit flags but no schema still needs the prompt/context runtime"
        );
    }

    /// pi `readBooleanEnv` (`:52-56`): absent => `None`; `"0"` => `false`; anything else => `true`.
    #[test]
    fn boolean_env_reads_match_pi_exactly() {
        let val = |v: Option<&str>| {
            let owned = v.map(str::to_string);
            read_boolean_env(&move |_| owned.clone(), "X")
        };
        assert_eq!(val(None), None);
        assert_eq!(val(Some("0")), Some(false));
        assert_eq!(val(Some("1")), Some(true));
        assert_eq!(val(Some("")), Some(true), "only the exact \"0\" is false");
        assert_eq!(val(Some("false")), Some(true), "pi does not parse words");
    }

    fn opts(
        inherit_project_context: bool,
        inherit_skills: bool,
        fanout_child: bool,
    ) -> PromptRewriteOptions {
        PromptRewriteOptions {
            inherit_project_context,
            // SUBA-101: these fixtures predate the global flag; inheriting keeps them unchanged.
            inherit_global_context: true,
            global_agent_dir: None,
            inherit_skills,
            fanout_child,
            structured_output: false,
        }
    }

    /// A prompt shaped like the real assembler's output (`cyrup-session/src/prompt/builder.rs`
    /// order: body, project context, skills, footer).
    fn assembled_prompt() -> String {
        [
            "You are a coding assistant operating inside cyrup.",
            "",
            "<project_context>",
            "",
            "Project-specific instructions follow.",
            "",
            "<project_instructions path=\"/repo/AGENTS.md\">",
            "NEVER commit to main.",
            "</project_instructions>",
            "",
            "</project_context>",
            "",
            SKILLS_OPEN,
            "<available_skills>",
            "  <skill>",
            "    <name>deploy</name>",
            "  </skill>",
            "</available_skills>",
            SKILLS_CLOSE,
            "",
            "Current date: 2026-08-07",
        ]
        .join("\n")
    }

    /// The prompt cyrup's builder REALLY writes, with a project context and a skill in it.
    ///
    /// [`assembled_prompt`] is a fixture "shaped like" that output and built from this module's own
    /// delimiter constants, so it can only confirm the constants to themselves. This one is built by
    /// the builder, which is what a child's `before_agent_start` handler is handed.
    fn built_prompt() -> String {
        use cyrup_session::prompt::{
            ContextFile, ContextScope, PromptInputs, SkillPointer, SystemPromptBuilder,
        };
        use std::sync::Arc;
        SystemPromptBuilder::new().build(&PromptInputs {
            selected_tools: Some(vec![Arc::from("read")]),
            cwd: PathBuf::from("/repo"),
            context_files: Arc::from(vec![ContextFile {
                path: PathBuf::from("/repo/AGENTS.md"),
                content: Arc::from("NEVER commit to main."),
                scope: ContextScope::Cwd,
            }]),
            skills: Arc::from(vec![SkillPointer {
                name: "deploy".to_string(),
                description: Some("ship it".to_string()),
                path: PathBuf::from("/skills/deploy/SKILL.md"),
                disable_model_invocation: false,
            }]),
            ..PromptInputs::default()
        })
    }

    #[test]
    fn the_strippers_cut_the_prompt_the_builder_really_writes() {
        let prompt = built_prompt();
        assert!(prompt.contains("NEVER commit to main.") && prompt.contains("<name>deploy</name>"));

        let no_context = rewrite_subagent_prompt(&prompt, &opts(false, true, false));
        assert!(
            !no_context.contains("NEVER commit to main."),
            "{no_context}"
        );
        assert!(
            no_context.contains("<name>deploy</name>"),
            "skills stay: {no_context}"
        );

        let no_skills = rewrite_subagent_prompt(&prompt, &opts(true, false, false));
        assert!(!no_skills.contains("<name>deploy</name>"), "{no_skills}");
        assert!(
            no_skills.contains("NEVER commit to main."),
            "context stays: {no_skills}"
        );
        assert!(
            no_skills.ends_with("<cwd>\n/repo\n</cwd>"),
            "and the sections after the cut survive: {no_skills}"
        );
    }

    #[test]
    fn inherit_project_context_false_removes_the_project_context_section() {
        let out = rewrite_subagent_prompt(&assembled_prompt(), &opts(false, true, false));
        assert!(
            !out.contains("NEVER commit to main."),
            "inherited AGENTS.md content must be gone"
        );
        assert!(!out.contains(PROJECT_CONTEXT_OPEN));
        assert!(!out.contains(PROJECT_CONTEXT_CLOSE));
        // Everything AROUND the section survives — this is a cut, not a truncation.
        assert!(out.contains("You are a coding assistant operating inside cyrup."));
        assert!(out.contains("Current date: 2026-08-07"));
        assert!(
            out.contains("<name>deploy</name>"),
            "skills were inherited and must remain"
        );
    }

    #[test]
    fn inherit_skills_false_removes_only_the_skills_section() {
        let out = rewrite_subagent_prompt(&assembled_prompt(), &opts(true, false, false));
        assert!(!out.contains("<name>deploy</name>"));
        assert!(!out.contains(SKILLS_OPEN));
        assert!(!out.contains(SKILLS_CLOSE));
        assert!(
            out.contains("NEVER commit to main."),
            "project context was inherited"
        );
        assert!(out.contains("Current date: 2026-08-07"));
    }

    #[test]
    fn inheriting_everything_still_prefixes_the_child_boundary() {
        let out = rewrite_subagent_prompt(&assembled_prompt(), &opts(true, true, false));
        assert!(out.starts_with(CHILD_SUBAGENT_BOUNDARY_INSTRUCTIONS));
        assert!(out.contains("NEVER commit to main."));
        assert!(out.contains("<name>deploy</name>"));
    }

    /// A fanout-authorized child gets the fanout boundary, never the "do not run subagents" one —
    /// the grant and the prompt must not contradict each other.
    #[test]
    fn a_fanout_child_gets_the_fanout_boundary_only() {
        let out = rewrite_subagent_prompt("BODY", &opts(true, true, true));
        assert!(out.starts_with(CHILD_FANOUT_BOUNDARY_INSTRUCTIONS));
        assert!(!out.contains("Do not propose or run subagents."));
        assert!(out.ends_with("\n\nBODY"));
    }

    /// Re-running the rewrite must not stack boundary blocks, and the SECOND run's flags win.
    #[test]
    fn the_rewrite_is_idempotent_and_the_latest_flags_win() {
        let once = rewrite_subagent_prompt("BODY", &opts(true, true, true));
        let twice = rewrite_subagent_prompt(&once, &opts(true, true, false));
        assert!(twice.starts_with(CHILD_SUBAGENT_BOUNDARY_INSTRUCTIONS));
        assert!(
            !twice.contains(CHILD_FANOUT_BOUNDARY_INSTRUCTIONS),
            "a stale fanout grant must not survive a re-run: {twice}"
        );
        assert_eq!(
            twice
                .matches("You are a child subagent, not the parent orchestrator.")
                .count(),
            1
        );
        assert!(twice.ends_with("\n\nBODY"));
    }

    #[test]
    fn a_declared_schema_appends_the_structured_output_instruction_under_the_boundary() {
        let out = rewrite_subagent_prompt(
            "BODY",
            &PromptRewriteOptions {
                structured_output: true,
                ..opts(true, true, false)
            },
        );
        assert!(out.starts_with(CHILD_SUBAGENT_BOUNDARY_INSTRUCTIONS));
        assert!(out.contains(STRUCTURED_OUTPUT_INSTRUCTION));
        let without = rewrite_subagent_prompt("BODY", &opts(true, true, false));
        assert!(!without.contains(STRUCTURED_OUTPUT_INSTRUCTION));
    }

    /// A prompt with neither section is returned as-is by the strips (only the boundary is added).
    /// A prompt shaped like the real assembler's output when the subagents extension's
    /// `resources_discover` contribution HAS registered (`extension.rs`): the `pi-subagents`
    /// operational skill sits alongside a normal project skill.
    fn assembled_prompt_with_orchestration_skill() -> String {
        [
            "You are a coding assistant operating inside cyrup.",
            "",
            SKILLS_OPEN,
            "<available_skills>",
            "  <skill>",
            "    <name>deploy</name>",
            "    <description>Ship a release</description>",
            "    <location>/repo/.cyrup/skills/deploy/SKILL.md</location>",
            "  </skill>",
            "  <skill>",
            "    <name>pi-subagents</name>",
            "    <description>Orchestrate subagents</description>",
            "    <location>/pkg/resources/skills/pi-subagents/SKILL.md</location>",
            "  </skill>",
            "</available_skills>",
            "",
            "Current date: 2026-08-09",
        ]
        .join("\n")
    }

    /// The orchestration skill is removed and EVERY other skill survives, byte for byte.
    #[test]
    fn the_orchestration_skill_entry_is_removed_and_others_survive() {
        let out = strip_subagent_orchestration_skill(&assembled_prompt_with_orchestration_skill());
        assert!(
            !out.contains("pi-subagents"),
            "the orchestration entry must be gone: {out}"
        );
        assert!(!out.contains("Orchestrate subagents"));
        assert!(
            out.contains("<name>deploy</name>"),
            "the unrelated skill survives: {out}"
        );
        assert!(out.contains("Ship a release"));
        assert!(out.contains("<available_skills>") && out.contains("</available_skills>"));
        assert_eq!(
            out.matches("<skill>").count(),
            1,
            "exactly one entry left: {out}"
        );
        assert!(out.contains("Current date: 2026-08-09"));
    }

    /// pi calls it UNCONDITIONALLY (`:108`), outside both inherit guards — so a child that inherits
    /// every OTHER skill still loses this one.
    #[test]
    fn a_child_that_inherits_skills_still_loses_the_orchestration_skill() {
        let out = rewrite_subagent_prompt(
            &assembled_prompt_with_orchestration_skill(),
            &opts(true, true, false),
        );
        assert!(
            out.contains("<name>deploy</name>"),
            "skills were inherited: {out}"
        );
        assert!(
            !out.contains("pi-subagents"),
            "the parent's orchestration skill must never survive into a child: {out}"
        );
    }

    /// A prompt with no orchestration entry is returned unchanged — no stray whitespace edits.
    #[test]
    fn stripping_the_orchestration_skill_is_a_no_op_when_absent() {
        let input = assembled_prompt();
        assert_eq!(strip_subagent_orchestration_skill(&input), input);
        assert_eq!(
            strip_subagent_orchestration_skill("no skills here"),
            "no skills here"
        );
    }

    /// Only an exact `<name>pi-subagents</name>` matches — a skill that merely MENTIONS the name in
    /// its description is left alone (pi's pattern anchors on the `<name>` element, `:47`).
    #[test]
    fn a_skill_that_only_mentions_the_name_is_not_removed() {
        let input = [
            "<available_skills>",
            "  <skill>",
            "    <name>delegation-guide</name>",
            "    <description>How to use pi-subagents effectively</description>",
            "  </skill>",
            "</available_skills>",
        ]
        .join("\n");
        assert_eq!(strip_subagent_orchestration_skill(&input), input);
    }

    #[test]
    fn stripping_a_missing_section_is_a_no_op() {
        assert_eq!(
            strip_project_context("no sections here"),
            "no sections here"
        );
        assert_eq!(
            strip_inherited_skills("no sections here"),
            "no sections here"
        );
    }

    fn custom(kind: &str) -> AgentMessage {
        AgentMessage::Custom {
            kind: kind.to_string(),
            payload: serde_json::json!({}),
            details: None,
            display: true,
            timestamp: None,
        }
    }

    fn tool_result(tool_name: &str) -> AgentMessage {
        AgentMessage::ToolResult(cyrup_agent::ToolResultMessage {
            duration_ms: None,
            tool_call_id: ToolCallId::from("tc-1"),
            tool_name: tool_name.to_string(),
            content: vec![Content::text("done")],
            details: None,
            usage: None,
            added_tool_names: Vec::new(),
            is_error: false,
            timestamp: 0,
            nested_calls: None,
        })
    }

    fn assistant(blocks: Vec<Content>) -> AgentMessage {
        let mut msg = cyrup_core::AssistantMessage::errored(
            "faux".into(),
            "m",
            Some("faux".into()),
            cyrup_core::StopReason::Stop,
            "x",
        );
        msg.content = blocks;
        AgentMessage::Assistant(std::sync::Arc::new(msg))
    }

    fn tool_call_block(name: &str) -> Content {
        Content::ToolCall(cyrup_core::ToolCall {
            id: ToolCallId::from("tc-1"),
            name: name.to_string(),
            arguments: serde_json::Map::new().into(),
            thought_signature: None,
            namespace: None,
        })
    }

    /// PERF-002 flipped the stripper to `&[Arc<AgentMessage>]`; these fixtures build owned
    /// messages, so wrap them at the call rather than restating each one.
    fn arcs(msgs: Vec<AgentMessage>) -> Vec<Arc<AgentMessage>> {
        msgs.into_iter().map(Arc::new).collect()
    }

    #[test]
    fn every_parent_only_custom_type_is_dropped_from_a_childs_context() {
        for kind in PARENT_ONLY_CUSTOM_MESSAGE_TYPES {
            let messages = vec![AgentMessage::user_text("task"), custom(kind)];
            let out = strip_parent_only_subagent_messages(&arcs(messages), false)
                .unwrap_or_else(|| panic!("{kind} must be stripped"));
            assert_eq!(out.len(), 1, "{kind} must be dropped");
        }
    }

    #[test]
    fn a_plain_child_loses_the_parents_subagent_calls_and_results() {
        let messages = vec![
            AgentMessage::user_text("task"),
            assistant(vec![
                Content::text("delegating"),
                tool_call_block("subagent"),
            ]),
            tool_result("subagent"),
            tool_result("bash"),
        ];
        let out = strip_parent_only_subagent_messages(&arcs(messages), false).expect("changed");
        assert_eq!(out.len(), 3, "only the subagent toolResult is dropped");
        match out.get(1).map(|m| m.as_ref()) {
            Some(AgentMessage::Assistant(a)) => {
                assert_eq!(a.content.len(), 1, "the subagent toolCall block is gone");
                assert!(matches!(a.content.first(), Some(Content::Text { .. })));
            }
            other => panic!("expected an assistant message, got {other:?}"),
        }
        assert!(
            matches!(out.get(2).map(|m| m.as_ref()), Some(AgentMessage::ToolResult(tr)) if tr.tool_name == "bash"),
            "an unrelated tool result must survive"
        );
    }

    /// An assistant message that was ONLY a `subagent` call has nothing left to say and is dropped
    /// (pi returns `undefined` for it, `:137`).
    #[test]
    fn an_assistant_message_that_was_only_a_subagent_call_is_dropped() {
        let messages = vec![assistant(vec![tool_call_block("subagent")])];
        let out = strip_parent_only_subagent_messages(&arcs(messages), false).expect("changed");
        assert!(out.is_empty());
    }

    /// A fanout-authorized child keeps its OWN delegation history — those calls are its work.
    #[test]
    fn a_fanout_child_keeps_its_own_subagent_history_but_still_loses_parent_notices() {
        let messages = vec![
            assistant(vec![tool_call_block("subagent")]),
            tool_result("subagent"),
            custom("subagent-notify"),
        ];
        let out = strip_parent_only_subagent_messages(&arcs(messages), true)
            .expect("the notice changed it");
        assert_eq!(out.len(), 2, "both subagent tool messages survive");
        assert!(
            out.iter()
                .all(|m| !matches!(m.as_ref(), AgentMessage::Custom { .. }))
        );
    }

    /// Nothing to strip must report NO change, so the dispatcher leaves the list untouched rather
    /// than treating an identical copy as a mutation.
    #[test]
    fn a_clean_context_reports_no_change() {
        let messages = vec![AgentMessage::user_text("task"), tool_result("bash")];
        assert!(strip_parent_only_subagent_messages(&arcs(messages), false).is_none());
    }
}

/// SUBA-096 — the child half of fast mode: pi `fast-mode-extension.ts` @v0.68.0, driven through the
/// real env resolver and the real `init` / `on_event` surface.
#[cfg(test)]
mod fast_mode_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use cyrup_ext::native::ExtMode;

    fn ctx() -> HostCtx {
        HostCtx::event(ExtMode::Json, false, PathBuf::from("/tmp"))
    }

    /// The parent's `FAST_MODE_ENV = "1"` alone arms the runtime, subscribes
    /// `before_provider_request`, and the handler adds `service_tier: "priority"` while leaving
    /// every other key — `model` included — as it was.
    ///
    /// Mutation killed: skipping the subscribe push (the host never delivers the event), or
    /// replacing the payload wholesale (`model` is lost).
    #[tokio::test]
    async fn fast_child_rewrites_the_provider_request() {
        let ext =
            prompt_runtime_extension_from(&|key| (key == FAST_MODE_ENV).then(|| "1".to_string()))
                .expect("builds")
                .expect("fast mode alone arms the runtime");
        let mut api = InitApi::new();
        ext.init(&mut api).await.expect("init");
        assert!(
            api.subscriptions()
                .contains(EventKind::BeforeProviderRequest)
        );
        let outcome = ext
            .on_event(
                &HostEvent::BeforeProviderRequest {
                    payload: serde_json::json!({"model": "gpt-5.6-luna", "input": []}),
                },
                &ctx(),
            )
            .await;
        let HookOutcome::Mutate(EventPatch::ProviderRequest(body)) = outcome else {
            panic!("a fast child must rewrite the request: {outcome:?}");
        };
        assert_eq!(
            body,
            serde_json::json!({"model": "gpt-5.6-luna", "input": [], "service_tier": "priority"})
        );
    }

    /// No marker (or any value but `"1"`) => no subscription and no rewrite. Mutation killed:
    /// arming on presence rather than on `"1"`, or pushing the subscription unconditionally.
    #[tokio::test]
    async fn a_child_without_the_marker_does_not_subscribe() {
        assert!(
            prompt_runtime_extension_from(&|_| None)
                .expect("builds")
                .is_none()
        );
        let ext =
            prompt_runtime_extension_from(&|key| (key == FAST_MODE_ENV).then(|| "0".to_string()))
                .expect("builds");
        assert!(ext.is_none(), "\"0\" is not fast");

        let plain = SubagentPromptRuntime::from_parts(None, None, false);
        let mut api = InitApi::new();
        plain.init(&mut api).await.expect("init");
        assert!(
            !api.subscriptions()
                .contains(EventKind::BeforeProviderRequest)
        );
    }

    /// pi's non-object passthrough: an array or string payload is returned unchanged.
    #[test]
    fn a_non_object_payload_passes_through() {
        for payload in [
            serde_json::json!([1, 2]),
            serde_json::json!("raw"),
            serde_json::Value::Null,
        ] {
            assert_eq!(rewrite_fast_mode_provider_request(&payload), payload);
        }
    }
}

/// SUBA-101 — the child half of `inheritGlobalContext`: pi `stripGlobalContext` /
/// `rewriteSubagentPrompt` (`subagent-prompt-runtime.ts:171-214,530-536` @v0.68.0), driven
/// through the pure strip and through the real env resolver + `before_agent_start` surface.
#[cfg(test)]
mod global_context_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use cyrup_ext::native::ExtMode;

    fn ctx() -> HostCtx {
        HostCtx::event(ExtMode::Json, false, PathBuf::from("/tmp"))
    }

    /// The assembler's exact shape (`cyrup-session/src/prompt/builder.rs` `emit_context_files`):
    /// global file first, then the project file.
    fn prompt_with(global: &Path, project: &Path) -> String {
        format!(
            "BODY\n\n<project_context>\n\nProject-specific instructions and guidelines:\n\n\
             <project_instructions path=\"{}\">\nGLOBAL RULE\n</project_instructions>\n\n\
             <project_instructions path=\"{}\">\nPROJECT RULE\n</project_instructions>\n\n\
             </project_context>\n\nCurrent working directory: /repo",
            global.display(),
            project.display()
        )
    }

    /// Only the file whose directory IS the agent dir goes; the project file and everything
    /// around the section stay byte-for-byte. A section left empty goes whole. Mutation killed:
    /// dropping the directory comparison (the project `AGENTS.md` is stripped too), or dropping
    /// the empty-section removal (an empty `<project_context>` shell survives).
    #[test]
    fn strip_global_context_removes_only_agent_dir_context_files() {
        let agent_dir = tempfile::tempdir().expect("tempdir");
        let global = agent_dir.path().join("AGENTS.md");
        let project = PathBuf::from("/repo/AGENTS.md");
        let out = strip_global_context(&prompt_with(&global, &project), agent_dir.path());
        assert!(!out.contains("GLOBAL RULE"), "{out}");
        assert!(out.contains("PROJECT RULE"), "{out}");
        assert!(out.contains("<project_context>"), "{out}");
        assert!(out.starts_with("BODY\n\n<project_context>"), "{out}");
        assert!(out.ends_with("Current working directory: /repo"), "{out}");

        // A non-context filename in the agent dir is not a global context file.
        let notes = agent_dir.path().join("NOTES.md");
        let kept = strip_global_context(&prompt_with(&notes, &project), agent_dir.path());
        assert!(kept.contains("GLOBAL RULE"), "{kept}");

        // Only the global file inherited: the whole section is dropped with its blank line.
        let only_global = format!(
            "BODY\n\n<project_context>\n\nProject-specific instructions and guidelines:\n\n\
             <project_instructions path=\"{}\">\nGLOBAL RULE\n</project_instructions>\n\n\
             </project_context>\n\nCurrent working directory: /repo",
            agent_dir.path().join("CLAUDE.MD").display()
        );
        let out = strip_global_context(&only_global, agent_dir.path());
        assert_eq!(out, "BODY\n\nCurrent working directory: /repo");
    }

    /// The canonical comparison (pi `canonicalDirectory`, `realpath`): a global file recorded
    /// through a symlinked path to the agent dir is still global.
    #[cfg(unix)]
    #[test]
    fn strip_global_context_compares_canonical_directories() {
        let root = tempfile::tempdir().expect("tempdir");
        let real = root.path().join("agent");
        std::fs::create_dir_all(&real).expect("mkdir");
        let link = root.path().join("agent-link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let out = strip_global_context(
            &prompt_with(
                &link.join("AGENTS.override.md"),
                Path::new("/repo/CLAUDE.md"),
            ),
            &real,
        );
        assert!(!out.contains("GLOBAL RULE"), "{out}");
        assert!(out.contains("PROJECT RULE"), "{out}");
    }

    /// Independent of the project flag in both directions (pi `:208-214`): project inherited +
    /// global not => only the global file goes; project not inherited => the whole section goes
    /// whatever the global flag says. Mutation killed: gating the global strip on the project
    /// flag, or dropping it.
    #[test]
    fn rewrite_applies_the_global_flag_independently_of_the_project_flag() {
        let agent_dir = tempfile::tempdir().expect("tempdir");
        let prompt = prompt_with(
            &agent_dir.path().join("AGENTS.md"),
            Path::new("/repo/AGENTS.md"),
        );
        let flags = |project: bool, global: bool| PromptRewriteOptions {
            inherit_project_context: project,
            inherit_global_context: global,
            global_agent_dir: Some(agent_dir.path().to_path_buf()),
            ..PromptRewriteOptions::default()
        };
        let out = rewrite_subagent_prompt(&prompt, &flags(true, false));
        assert!(
            !out.contains("GLOBAL RULE") && out.contains("PROJECT RULE"),
            "{out}"
        );
        let out = rewrite_subagent_prompt(&prompt, &flags(true, true));
        assert!(
            out.contains("GLOBAL RULE") && out.contains("PROJECT RULE"),
            "{out}"
        );
        let out = rewrite_subagent_prompt(&prompt, &flags(false, true));
        assert!(
            !out.contains("GLOBAL RULE") && !out.contains("PROJECT RULE"),
            "{out}"
        );
    }

    async fn rewritten_by_runtime(env: &[(&str, &str)], system_prompt: &str) -> String {
        let owned: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        let ext = prompt_runtime_extension_from(&move |key| {
            owned.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
        })
        .expect("builds")
        .expect("an inherit flag arms the runtime");
        let mut api = InitApi::new();
        ext.init(&mut api).await.expect("init");
        assert!(api.subscriptions().contains(EventKind::BeforeAgentStart));
        match ext
            .on_event(
                &HostEvent::BeforeAgentStart {
                    prompt: "task".to_string(),
                    images: serde_json::Value::Null,
                    system_prompt: system_prompt.to_string(),
                    options: serde_json::Value::Null,
                    injected: Vec::new(),
                },
                &ctx(),
            )
            .await
        {
            HookOutcome::Mutate(EventPatch::SystemPromptAndInject {
                system: Some(system),
                ..
            }) => system,
            other => panic!("the child rewrites its prompt: {other:?}"),
        }
    }

    /// The production path: the parent's `CYRUP_SUBAGENT_INHERIT_GLOBAL_CONTEXT=0` reaches the
    /// child's `before_agent_start` rewrite, which strips the file its loader read from the agent
    /// dir THIS child's env resolves (`CYRUP_CODING_AGENT_DIR` here, pi `getAgentDir()`), and `1` /
    /// an absent var (pi `inheritGlobalContext ?? true`) keeps it. The global var ALONE also arms
    /// the rewrite (pi `:533`). Mutation killed: not reading the var, reading it with the wrong
    /// default, leaving it out of the arming condition, or not handing the env-resolved agent dir
    /// to the options (the strip then compares against a different dir and keeps the file).
    #[tokio::test]
    async fn the_child_runtime_strips_global_context_when_the_parent_says_so() {
        let agent_dir = tempfile::tempdir().expect("tempdir");
        let dir = agent_dir.path().display().to_string();
        let dir = dir.as_str();
        let agent_key = cyrup_config::paths::ENV_CODING_AGENT_DIR;
        let prompt = prompt_with(
            &agent_dir.path().join("AGENTS.md"),
            Path::new("/repo/AGENTS.md"),
        );
        let stripped = rewritten_by_runtime(
            &[
                (agent_key, dir),
                (INHERIT_PROJECT_CONTEXT_ENV, "1"),
                (INHERIT_GLOBAL_CONTEXT_ENV, "0"),
            ],
            &prompt,
        )
        .await;
        assert!(!stripped.contains("GLOBAL RULE"), "{stripped}");
        assert!(stripped.contains("PROJECT RULE"), "{stripped}");

        let kept = rewritten_by_runtime(
            &[
                (agent_key, dir),
                (INHERIT_PROJECT_CONTEXT_ENV, "1"),
                (INHERIT_GLOBAL_CONTEXT_ENV, "1"),
            ],
            &prompt,
        )
        .await;
        assert!(kept.contains("GLOBAL RULE"), "{kept}");

        let legacy = rewritten_by_runtime(
            &[(agent_key, dir), (INHERIT_PROJECT_CONTEXT_ENV, "1")],
            &prompt,
        )
        .await;
        assert!(
            legacy.contains("GLOBAL RULE"),
            "absent var inherits: {legacy}"
        );

        let alone = rewritten_by_runtime(
            &[(agent_key, dir), (INHERIT_GLOBAL_CONTEXT_ENV, "0")],
            &prompt,
        )
        .await;
        assert!(!alone.contains("GLOBAL RULE"), "{alone}");
        assert!(alone.contains("PROJECT RULE"), "{alone}");
    }
}

/// SUBA-105 — the child half of `acceptance.report`: the `structured_output` tool as
/// [`prompt_runtime_from_env`] arms it from the parent's env hand-off (pi
/// `registerStructuredOutputTool`, `subagent-prompt-runtime.ts:405-440` @v0.68.0, over the file
/// capture `createStructuredOutputFileCapture`, `structured-output.ts:203-214`).
#[cfg(test)]
mod structured_acceptance_report_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use super::*;
    use crate::exec::structured::{
        MISSING_STRUCTURED_ACCEPTANCE_REPORT_ERROR, STRUCTURED_OUTPUT_ACCEPTANCE_REPORT_ENV,
        STRUCTURED_OUTPUT_ACCEPTANCE_REPORT_MODE_ENV,
    };

    struct Child {
        _dir: tempfile::TempDir,
        output: PathBuf,
        report: PathBuf,
        tool: Arc<StructuredOutputTool>,
    }

    /// Build the child runtime exactly as a spawned child does — from its environment — with the
    /// report channel set to `mode` (`None` = the parent sent no report channel: `report: "off"`).
    fn child(mode: Option<&str>) -> Child {
        let dir = tempfile::tempdir().unwrap();
        let schema_path = dir.path().join("schema.json");
        std::fs::write(
            &schema_path,
            serde_json::to_vec(&serde_json::json!({
                "type": "object",
                "properties": { "ok": { "type": "boolean" } },
                "required": ["ok"],
            }))
            .unwrap(),
        )
        .unwrap();
        let output = dir.path().join("output.json");
        let report = dir.path().join("acceptance-report.json");
        let env: std::collections::HashMap<&str, String> = [
            (
                STRUCTURED_OUTPUT_SCHEMA_ENV,
                schema_path.display().to_string(),
            ),
            (STRUCTURED_OUTPUT_CAPTURE_ENV, output.display().to_string()),
        ]
        .into_iter()
        .chain(mode.into_iter().flat_map(|mode| {
            [
                (
                    STRUCTURED_OUTPUT_ACCEPTANCE_REPORT_ENV,
                    report.display().to_string(),
                ),
                (
                    STRUCTURED_OUTPUT_ACCEPTANCE_REPORT_MODE_ENV,
                    mode.to_string(),
                ),
            ]
        }))
        .collect();
        let runtime = prompt_runtime_from_env(&|key| env.get(key).cloned())
            .expect("builds")
            .expect("a structured child gets the runtime");
        let tool = runtime
            .tool
            .clone()
            .expect("the structured_output tool is armed");
        Child {
            _dir: dir,
            output,
            report,
            tool,
        }
    }

    async fn call(
        tool: &StructuredOutputTool,
        params: serde_json::Value,
    ) -> Result<ToolResult, ToolError> {
        tool.execute(
            ToolCallId::from("so"),
            params,
            CancelToken::new(),
            Box::new(|_| {}),
        )
        .await
    }

    fn valid_report() -> serde_json::Value {
        serde_json::json!({
            "criteriaSatisfied": [{ "id": "proof", "status": "satisfied", "evidence": "ok is true" }],
            "residualRisks": ["none"],
        })
    }

    /// `report: "on"` (`subagent-prompt-runtime.ts:406-433`): `acceptanceReport` is advertised
    /// and REQUIRED, a call without one is refused with pi's exact text, a malformed one is
    /// refused with `validateAcceptanceReport`'s errors, and neither refusal captures anything —
    /// the parent must not read a value whose report was not accepted.
    #[tokio::test]
    async fn a_required_report_is_enforced_before_anything_is_captured() {
        let child = child(Some("required"));
        let params = child.tool.parameters();
        assert_eq!(
            params["properties"]["acceptanceReport"],
            serde_json::json!({ "type": "object" })
        );
        assert_eq!(
            params["required"],
            serde_json::json!(["value", "acceptanceReport"])
        );

        let missing = call(&child.tool, serde_json::json!({ "value": { "ok": true } }))
            .await
            .expect_err("a required report must be supplied");
        assert_eq!(
            missing.to_string(),
            MISSING_STRUCTURED_ACCEPTANCE_REPORT_ERROR
        );

        let malformed = call(
            &child.tool,
            serde_json::json!({ "value": { "ok": true }, "acceptanceReport": { "criteriaSatisfied": "all" } }),
        )
        .await
        .expect_err("a malformed report is refused");
        assert!(
            malformed.to_string().starts_with(
                "Invalid structured output acceptance report: acceptanceReport.criteriaSatisfied"
            ),
            "{malformed}"
        );
        assert!(!child.output.exists() && !child.report.exists());

        call(
            &child.tool,
            serde_json::json!({ "value": { "ok": true }, "acceptanceReport": valid_report() }),
        )
        .await
        .expect("a valid value with a valid report is captured");
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&child.report).unwrap()).unwrap();
        assert_eq!(written, valid_report());
        assert!(child.output.exists());
    }

    /// The default (`optional`): the parameter is advertised but not required, a report is
    /// captured when sent, and a later call without one REMOVES the stale file
    /// (`createStructuredOutputFileCapture`'s `unlinkSync`, `structured-output.ts:209-210`), so
    /// the parent can never read an earlier call's report beside a later call's value.
    #[tokio::test]
    async fn an_optional_report_is_captured_when_sent_and_cleared_when_not() {
        let child = child(Some("optional"));
        assert_eq!(
            child.tool.parameters()["required"],
            serde_json::json!(["value"])
        );
        assert!(
            child.tool.parameters()["properties"]
                .get("acceptanceReport")
                .is_some()
        );

        call(
            &child.tool,
            serde_json::json!({ "value": { "ok": true }, "acceptanceReport": valid_report() }),
        )
        .await
        .expect("captured");
        assert!(child.report.exists());

        call(&child.tool, serde_json::json!({ "value": { "ok": false } }))
            .await
            .expect("an optional report may be omitted");
        assert!(!child.report.exists(), "the stale report must be removed");
        let written: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&child.output).unwrap()).unwrap();
        assert_eq!(written, serde_json::json!({ "ok": false }));
    }

    /// `report: "off"` sends no channel: the tool has no `acceptanceReport` parameter at all
    /// (`createStructuredOutputToolParameters` without `acceptanceReport`, `structured-output.ts:64-74`).
    #[test]
    fn no_report_channel_advertises_no_acceptance_report_parameter() {
        let child = child(None);
        assert!(
            child.tool.parameters()["properties"]
                .get("acceptanceReport")
                .is_none()
        );
        assert_eq!(
            child.tool.parameters()["required"],
            serde_json::json!(["value"])
        );
    }
}
