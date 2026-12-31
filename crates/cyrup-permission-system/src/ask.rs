//! The human-prompt seam (port of pi `permission-dialog.ts:1-159` + `promptPermission`). A permission
//! `ask` that must reach a human goes through an [`AskChannel`]. Two backends:
//!
//! - [`LocalAskChannel`] (P-1, now live): calls `HostServices::select` (multi-line compacted title,
//!   the 4 pi options, optional timeout) then, on "Reject with Reason", `HostServices::input`
//!   (`permission-dialog.ts:114-159`). Reached from native code through the late-bound
//!   `Arc<dyn HostServices>` slot (`NativeExtension::set_host_services`, reconciliation §2 item 1).
//! - [`NoOpAskChannel`]: the fail-closed fallback for a headless/no-UI context — an `ask` FAIL-CLOSES
//!   to `Block` (never silently allows, never hangs), mirroring pi's `confirmPermission` headless
//!   `{approved:false}` (`index.ts:1506-1513`) and pi's `canResolveAskPermissionRequest` block
//!   (`index.ts:2452-2467`).
//! - [`ForwardingAskChannel`] (P-4, now live): the child→parent ask-forwarding channel. When an
//!   ask-tier decision fires inside a subagent CHILD (headless, no local human), it writes a
//!   nonce-bound REQUEST into the PARENT session's filesystem spool (addressed by the
//!   `CYRUP_SUBAGENT_PARENT_SESSION` anchor) and BLOCKS on the bound RESPONSE up to the forwarding
//!   timeout — a faithful port of pi's `confirmPermission` subagent branch → `waitForForwarded
//!   PermissionApproval` (`index.ts:1514-1518,1255-1355`). The transport itself lives in
//!   [`crate::forwarding`]; this channel is the thin `AskChannel` adapter the gate installs on a child.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use cyrup_ext::{DialogOptions, DialogToolCall, HostServices, HostServicesSlot};

/// pi `permission-dialog.ts:1` — SIX decision states. The dialog emits `Once`/`Always`/`Reject`;
/// other paths (yolo auto-approve, forwarding) emit the rest. The `serde` `snake_case` rename
/// reproduces pi's EXACT on-the-wire strings — `"approved" | "denied" | "denied_with_reason" |
/// "once" | "always" | "reject"` (`permission-dialog.ts:1`, `isPermissionDecisionState` `index.ts`)
/// — so the child→parent forwarding response file (`forwarding.rs`, pi `index.ts:1483-1492`) is a
/// byte-faithful port of pi's `ForwardedPermissionResponse.state` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionDecisionState {
    Approved,
    Denied,
    DeniedWithReason,
    Once,
    Always,
    Reject,
}

/// pi `permission-dialog.ts:3-7` — the resolved prompt decision.
#[derive(Debug, Clone)]
pub struct PermissionPromptDecision {
    pub approved: bool,
    pub state: PermissionDecisionState,
    pub denial_reason: Option<String>,
    /// [CYRUP-DELTA] The human also refused the rest of the script, which ends it
    /// ([`REJECT_SCRIPT_OPTION`]). pi has no nested calls, so no such answer.
    pub reject_script: bool,
}

/// Options for a prompt (pi `requestPermissionDecisionFromUi` opts): an optional timeout after which
/// the dialog auto-rejects. Phase 0 carries it for shape parity; `NoOpAskChannel` ignores it.
#[derive(Debug, Clone, Default)]
pub struct PromptOpts {
    /// [CYRUP-DELTA] Offer [`REJECT_SCRIPT_OPTION`] after the four of pi's dialog. Set for a call
    /// another tool made (a `codemode` script's `tools.bash(...)`), which can be one of hundreds the
    /// script makes: without it the only way out of a script that asks for each is to answer each.
    pub offer_script_reject: bool,
    pub timeout: Option<std::time::Duration>,
    /// pi `PermissionDecisionRequestOptions.timeoutDenialReason` (`permission-dialog.ts:19`): the
    /// denial reason attached to the decision when the dialog resolves via the fallback branch —
    /// plain "Reject", ESC/`None`, or an actual timeout (`permission-dialog.ts:155-158`) — NOT just a
    /// literal timeout, despite the field's name. `None` reproduces pi's plain
    /// `{approved:false,state:"reject"}` (no `denialReason`) when the caller configured no reason
    /// (e.g. a bare local ask, not a forwarded prompt with `forwardedPromptTimeoutSeconds` set).
    pub timeout_denial_reason: Option<String>,
    /// [CYRUP-DELTA] The call that is asked about, for [`DialogOptions::tool_call`].
    pub tool_call: Option<DialogToolCall>,
}

/// The outcome of an [`AskChannel::confirm`] round-trip.
#[derive(Debug, Clone)]
pub enum AskOutcome {
    /// A human (or yolo/forwarding) produced a decision (allow-once / allow-always / reject).
    Decided(PermissionPromptDecision),
    /// No live channel is reachable (headless / no UI) — the gate fail-closes to `Block`. The live
    /// [`LocalAskChannel`] never yields this (it always resolves to a decision, rejecting on
    /// timeout/ESC); only [`NoOpAskChannel`] does.
    NoLiveChannel,
}

/// The single async human-prompt seam. Two backends: `NoOpAskChannel` (Phase 0) and the future
/// `LocalAskChannel` (P-1).
#[async_trait]
pub trait AskChannel: Send + Sync {
    async fn confirm(&self, title: &str, message: &str, opts: PromptOpts) -> AskOutcome;
}

/// The fail-closed Phase-0 channel: always [`AskOutcome::NoLiveChannel`]. Never panics, never
/// allows.
#[derive(Debug, Default)]
pub struct NoOpAskChannel;

#[async_trait]
impl AskChannel for NoOpAskChannel {
    async fn confirm(&self, _title: &str, _message: &str, _opts: PromptOpts) -> AskOutcome {
        AskOutcome::NoLiveChannel
    }
}

// ---------------------------------------------------------------- the live in-session dialog (P-1)

/// pi `permission-dialog.ts:24-28` — the four options, in pi's exact order.
///
/// `pub` because a FRONT-END has to recognise this exact list to render the dialog as a permission
/// prompt rather than as an arbitrary extension menu: `cyrup_acp::permission` matches the whole
/// four-option list, in this order, to decide whether to advertise ACP `PermissionOptionKind`s
/// (gap-analysis 15 `ACP-145`). Matching the WHOLE list is the point — a per-string match would let
/// a guest menu that merely happens to contain `"Reject"` be dressed with permission affordances —
/// and that is only checkable against the strings themselves, which is why they are exported rather
/// than duplicated.
pub const PERMISSION_DIALOG_OPTIONS: [&str; 4] = [
    APPROVE_ONCE_OPTION,
    APPROVE_ALWAYS_OPTION,
    REJECT_OPTION,
    REJECT_WITH_REASON_OPTION,
];

/// [CYRUP-DELTA] The fifth option of the dialog for a call another tool made: refuse this call and
/// end the script that made it, without a dialog for each of its other calls. pi has no nested
/// calls, so no such option.
///
/// The refusal is a block that asks its caller to stop ([`cyrup_core::TerminateHint::Terminate`],
/// pi's `ToolCallEventResult.terminate`), and for a nested call the caller is the script: the
/// `codemode` tool ends the script there (PERM-046), so the script never sees the refusal, makes no
/// further call, and its result tells the model `Script stopped:` with this refusal. The calls of
/// the same script that are still on their way through the gate are refused the same way without
/// a dialog (the per-parent memory in `extension/prompt.rs`). What the script did before the
/// refusal is not undone: nothing can retract a file written or a command run.
pub const REJECT_SCRIPT_OPTION: &str = "Reject All From This Script";

/// [`PERMISSION_DIALOG_OPTIONS`] with [`REJECT_SCRIPT_OPTION`] after them: the dialog of a call another
/// tool made. `pub` for the reason [`PERMISSION_DIALOG_OPTIONS`] is.
pub const PERMISSION_DIALOG_SCRIPT_OPTIONS: [&str; 5] = [
    APPROVE_ONCE_OPTION,
    APPROVE_ALWAYS_OPTION,
    REJECT_OPTION,
    REJECT_WITH_REASON_OPTION,
    REJECT_SCRIPT_OPTION,
];

/// The reason a call refused by [`REJECT_SCRIPT_OPTION`] carries: what the `codemode` result shows
/// the model after `Script stopped:`.
pub(crate) const SCRIPT_REJECTED_REASON: &str = "the user rejected this script and stopped it";

const APPROVE_ONCE_OPTION: &str = "Allow Once";
const APPROVE_ALWAYS_OPTION: &str = "Allow Always";
const REJECT_OPTION: &str = "Reject";
const REJECT_WITH_REASON_OPTION: &str = "Reject with Reason";
/// pi `permission-dialog.ts:34-35`.
const PERMISSION_DIALOG_MAX_VISIBLE_LINES: usize = 32;
const PERMISSION_DIALOG_MAX_VISIBLE_CHARACTERS: usize = 2_200;

/// The live in-session human dialog (pi `requestPermissionDecisionFromUi`,
/// `permission-dialog.ts:114-159`): `select(compact("{title}\n{message}"), [4 options], {timeout?})`,
/// then on "Reject with Reason" a second `input(...)`. Maps to `HostServices::select` +
/// `HostServices::input` (NOT `confirm` — port doc §7.3). `HostServices::{select,input}` are the SYNC
/// blocking bridges (`cyrup-session-svc::LiveHostServices::ui_roundtrip` → `block_in_place`); they run
/// on the blocking pool (see [`LocalAskChannel::confirm`]) while the caller (the permission gate)
/// holds a P-3 [`cyrup_ext::HumanWaitGuard`] so the dispatcher's invocation budget is suspended for the
/// human latency instead of failing OPEN. `REJECT_OPTION`, ESC/`None`, and a timeout all resolve to
/// `reject` (`permission-dialog.ts:155-158`), so the gate always fail-CLOSES on anything but an
/// explicit allow.
pub struct LocalAskChannel {
    services: Arc<dyn HostServices>,
}

impl LocalAskChannel {
    #[must_use]
    pub fn new(services: Arc<dyn HostServices>) -> Self {
        Self { services }
    }

    /// The dialog itself, synchronous end to end: `select`, and for "Reject with Reason" the
    /// follow-up `input`. Runs on the blocking pool; see [`AskChannel::confirm`] below.
    fn ask_blocking(
        services: &dyn HostServices,
        title: &str,
        prompt: &str,
        dialog_opts: &DialogOptions,
        timeout_denial_reason: Option<String>,
        offer_script_reject: bool,
    ) -> PermissionPromptDecision {
        let options = if offer_script_reject {
            serde_json::json!(PERMISSION_DIALOG_SCRIPT_OPTIONS)
        } else {
            serde_json::json!(PERMISSION_DIALOG_OPTIONS)
        };
        let selected = services.select(prompt, &options, dialog_opts);

        match selected.as_deref() {
            Some(REJECT_SCRIPT_OPTION) if offer_script_reject => PermissionPromptDecision {
                approved: false,
                state: PermissionDecisionState::Reject,
                denial_reason: Some(SCRIPT_REJECTED_REASON.to_string()),
                reject_script: true,
            },
            Some(APPROVE_ONCE_OPTION) => PermissionPromptDecision {
                approved: true,
                state: PermissionDecisionState::Once,
                denial_reason: None,
                reject_script: false,
            },
            Some(APPROVE_ALWAYS_OPTION) => PermissionPromptDecision {
                approved: true,
                state: PermissionDecisionState::Always,
                denial_reason: None,
                reject_script: false,
            },
            Some(REJECT_WITH_REASON_OPTION) => {
                // pi `permission-dialog.ts:141-153`: a second `input` for the (optional) reason.
                let reason = services
                    .input(
                        &format!("{title}\nShare why this request was denied (optional)."),
                        Some("Reason shown back to the agent"),
                        &DialogOptions::default(),
                    )
                    .map(|r| r.trim().to_string())
                    .filter(|r| !r.is_empty());
                PermissionPromptDecision {
                    approved: false,
                    state: PermissionDecisionState::Reject,
                    denial_reason: reason,
                    reject_script: false,
                }
            }
            // Plain "Reject", ESC/`None`, or a timeout → reject (pi `permission-dialog.ts:155-158`),
            // carrying the caller's configured `timeoutDenialReason` (if any) onto the decision — pi
            // attaches it on EVERY fallback outcome, not just a literal timeout.
            _ => PermissionPromptDecision {
                approved: false,
                state: PermissionDecisionState::Reject,
                denial_reason: timeout_denial_reason,
                reject_script: false,
            },
        }
    }
}

#[async_trait]
impl AskChannel for LocalAskChannel {
    /// [CYRUP-DELTA] The dialog runs on the blocking pool; pi awaits a promise.
    ///
    /// `LiveHostServices::ui_roundtrip` is `block_in_place` + `block_on`, which hands the worker's
    /// OTHER tasks to another thread but keeps THIS task blocked. Called inline, this future never
    /// returned `Pending` while the dialog was open, so nothing that polls it could get a word in: not
    /// `NativeHandle::invoke_in`'s race against the call's cancel token, and not the supervisor of a
    /// `codemode` script, which polls a nested call's future once itself
    /// (`sandbox/execution.rs`'s `start_call`) and so sat inside the dialog with its `timeout_ms`
    /// deadline, its abort and its session close all unserved until a human answered. Awaiting a
    /// blocking-pool task parks the future at the dialog instead, as pi's awaited `ui.select` does
    /// and as `ask_user_question` does. A cancelled call then drops the handler (`invoke_in`),
    /// which drops this future, and the agent reports "Operation aborted"; the answer, when it
    /// comes, is discarded. The dialog itself stays on the client until it is answered, because
    /// `HostServices::select` takes no cancellation of its own.
    async fn confirm(&self, title: &str, message: &str, opts: PromptOpts) -> AskOutcome {
        let prompt = compact_permission_prompt_for_select(&format!("{title}\n{message}"));
        // pi passes `{timeout}` only when a positive, finite timeout is set (`permission-dialog.ts:122`);
        // otherwise the select blocks until the human answers.
        let dialog_opts = DialogOptions {
            timeout_ms: opts
                .timeout
                .and_then(|d| u64::try_from(d.as_millis()).ok())
                .filter(|ms| *ms > 0),
            signal_id: None,
            tool_call: opts.tool_call,
        };
        let services = Arc::clone(&self.services);
        let title_owned = title.to_string();
        let timeout_denial_reason = opts.timeout_denial_reason.clone();
        let offer_script_reject = opts.offer_script_reject;
        let asked = tokio::task::spawn_blocking(move || {
            Self::ask_blocking(
                services.as_ref(),
                &title_owned,
                &prompt,
                &dialog_opts,
                timeout_denial_reason,
                offer_script_reject,
            )
        })
        .await;
        // A dialog that panicked or whose runtime went away is no answer: fail CLOSED, with the
        // caller's configured reason as every other non-allow outcome carries.
        let decision = asked.unwrap_or(PermissionPromptDecision {
            approved: false,
            state: PermissionDecisionState::Reject,
            denial_reason: opts.timeout_denial_reason,
            reject_script: false,
        });
        AskOutcome::Decided(decision)
    }
}

/// pi `splitPromptLines` (`permission-dialog.ts:37-39`): split on `/\r\n|\r|\n/` — each of `\r\n`,
/// `\r`, `\n` is ONE boundary (so `\r\n` yields no spurious empty line between the two chars).
fn split_prompt_lines(value: &str) -> Vec<String> {
    value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(str::to_string)
        .collect()
}

/// pi `formatPromptCompactionNotice` (`permission-dialog.ts:41-49`).
fn format_prompt_compaction_notice(omitted_lines: usize, omitted_characters: usize) -> String {
    let mut parts: Vec<String> = Vec::new();
    if omitted_lines > 0 {
        parts.push(format!(
            "{omitted_lines} {}",
            if omitted_lines == 1 { "line" } else { "lines" }
        ));
    }
    if omitted_characters > 0 {
        parts.push(format!(
            "{omitted_characters} {}",
            if omitted_characters == 1 {
                "character"
            } else {
                "characters"
            }
        ));
    }
    let summary = if parts.is_empty() {
        "content".to_string()
    } else {
        parts.join(" and ")
    };
    format!(
        "[Permission prompt compacted: omitted {summary} to keep the permission dialog usable.]"
    )
}

/// JS `String.prototype.length` — UTF-16 CODE UNITS, not Unicode scalars and not UTF-8 bytes.
///
/// PERM-030 established this convention for `gate.rs`'s inline formatters and `wildcard.rs:81`, but
/// its "crate-wide sweep for `chars().count()` standing in for JS `String.length`" missed
/// `permission-dialog.ts`'s compaction, which is the OTHER half of the same human-facing dialog.
/// Every length in [`compact_permission_prompt_for_select`] is a `value.length` upstream
/// (`permission-dialog.ts:53`, `:63`, `:65`, `:74`), so an emoji in a bash command, a path or
/// `write` content counted 1 here and 2 upstream — shifting the 2 200-unit threshold, the cut point,
/// and the `omitted N characters` the notice reports.
fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

/// JS `value.slice(0, max_units)` measured in UTF-16 code units.
///
/// \[CYRUP-DELTA] JS can cut mid-surrogate-pair and produce a lone surrogate; a Rust `String`
/// cannot hold one, so a cut that would land inside a pair backs up to the preceding char boundary.
/// The difference is at most one code unit and it shows less rather than producing an unpaired
/// surrogate — the same delta PERM-030 recorded for `gate::truncate_inline_text`.
fn slice_utf16(value: &str, max_units: usize) -> &str {
    if utf16_len(value) <= max_units {
        return value;
    }
    let mut units = 0usize;
    let mut end = 0usize;
    for (index, ch) in value.char_indices() {
        let width = ch.len_utf16();
        if units + width > max_units {
            end = index;
            break;
        }
        units += width;
        end = index + ch.len_utf8();
    }
    value.get(..end).unwrap_or("")
}

/// pi `compactPermissionPromptForSelect` (`permission-dialog.ts:51-84`): a UX guard capping the
/// dialog body to 32 lines / 2200 chars, appending a compaction notice. Pure; ported for fidelity.
fn compact_permission_prompt_for_select(value: &str) -> String {
    let lines = split_prompt_lines(value);
    if lines.len() <= PERMISSION_DIALOG_MAX_VISIBLE_LINES
        && utf16_len(value) <= PERMISSION_DIALOG_MAX_VISIBLE_CHARACTERS
    {
        return value.to_string();
    }

    let max_prefix_lines = PERMISSION_DIALOG_MAX_VISIBLE_LINES.saturating_sub(1).max(1);
    let prefix_lines: Vec<String> = lines.iter().take(max_prefix_lines).cloned().collect();
    let omitted_lines = lines.len().saturating_sub(prefix_lines.len());
    let mut prefix = prefix_lines.join("\n");

    for _ in 0..3 {
        let omitted_characters = utf16_len(value).saturating_sub(utf16_len(&prefix));
        let notice = format_prompt_compaction_notice(omitted_lines, omitted_characters);
        let separator_length = usize::from(!prefix.trim_end().is_empty());
        let max_prefix_characters = PERMISSION_DIALOG_MAX_VISIBLE_CHARACTERS
            .saturating_sub(utf16_len(&notice))
            .saturating_sub(separator_length);

        if utf16_len(&prefix) <= max_prefix_characters {
            let trimmed = prefix.trim_end();
            return if trimmed.is_empty() {
                notice
            } else {
                format!("{trimmed}\n{notice}")
            };
        }
        prefix = slice_utf16(&prefix, max_prefix_characters)
            .trim_end()
            .to_string();
    }

    let omitted_characters = utf16_len(value).saturating_sub(utf16_len(&prefix));
    let notice = format_prompt_compaction_notice(omitted_lines, omitted_characters);
    let trimmed = prefix.trim_end();
    if trimmed.is_empty() {
        notice
    } else {
        format!("{trimmed}\n{notice}")
    }
}

// ------------------------------------------------------ the child→parent forwarding channel (P-4)

/// The CHILD-side ask-forwarding channel (pi `confirmPermission` subagent branch →
/// `waitForForwardedPermissionApproval`, `index.ts:1514-1518,1255-1355`). Installed as the gate's
/// `ask_channel` on a subagent child (`extension/construct.rs` `new_forwarding_child`). When an
/// ask-tier decision fires with no local human, [`Self::confirm`] hands the prompt `message` to
/// [`crate::forwarding::wait_for_forwarded_approval`], which writes a nonce-bound REQUEST into the
/// PARENT session's spool (addressed by the `CYRUP_SUBAGENT_PARENT_SESSION` anchor) and BLOCKS on
/// the bound RESPONSE up to `timeout` (pi's `PERMISSION_FORWARDING_TIMEOUT_MS`, 10-min default;
/// [`crate::forwarding::resolve_child_wait_timeout`]). Any failure (no anchor, spool unavailable,
/// timeout) resolves to a DENY decision — so the gate always fail-CLOSES, never hangs, never
/// allows.
///
/// The blocking wait is awaited by the gate UNDER a [`cyrup_ext::HostCtx::begin_human_wait`] P-3
/// guard (`extension/prompt.rs` `resolve_ask`), so the dispatcher's 5s invocation budget is
/// SUSPENDED for the (remote-human-latency, ≫5s) forward instead of firing and fail-OPENing the
/// child's tool.
pub struct ForwardingAskChannel {
    /// The agent dir whose `sessions/permission-forwarding/…` subtree is the shared spool root (pi
    /// `PI_AGENT_DIR`; both parent and child resolve the same path).
    agent_dir: PathBuf,
    /// The child's blocking-wait bound (pi `PERMISSION_FORWARDING_TIMEOUT_MS`, `index.ts:1314`).
    timeout: Duration,
    /// The SHARED late-bound capability slot (the SAME [`HostServicesSlot`] the owning extension's
    /// `set_host_services` fills). Read only for the requester session id metadata
    /// (`ctx.sessionManager.getSessionId()`, pi `index.ts:1259`); the forward never REQUIRES it (a
    /// child with no live backend forwards with a `"unknown"` requester id — binding keys on the
    /// PARENT id + nonce, not the requester).
    host_services: Arc<HostServicesSlot>,
    /// PERM-008 — the SAME shared audit trail the owning extension writes its gate entries into
    /// (pi's module-scope `extensionLogger`/`reportedLoggingWarnings` pair). The child's forwarding
    /// path writes four of upstream's eleven forwarding entries through it.
    audit: Arc<crate::logging::AuditTrail>,
}

impl ForwardingAskChannel {
    #[must_use]
    pub fn new(
        agent_dir: PathBuf,
        timeout: Duration,
        host_services: Arc<HostServicesSlot>,
        audit: Arc<crate::logging::AuditTrail>,
    ) -> Self {
        Self {
            agent_dir,
            timeout,
            host_services,
            audit,
        }
    }
}

#[async_trait]
impl AskChannel for ForwardingAskChannel {
    async fn confirm(&self, _title: &str, message: &str, opts: PromptOpts) -> AskOutcome {
        // pi `resolvePermissionForwardingTargetSessionId` subagent branch (`permission-forwarding.ts:
        // 139-145`): the target is the direct parent, from the `CYRUP_SUBAGENT_PARENT_SESSION` anchor
        // (pi `PI_AGENT_ROUTER_PARENT_SESSION_ID`). Empty/absent ⇒ `wait_for_forwarded_approval`
        // resolves to deny (fail-closed), matching pi's null-target deny (`index.ts:1267-1272`).
        let target =
            crate::envx::var(cyrup_ext_subagents::PARENT_SESSION_ENV_VAR).unwrap_or_default();
        // pi `getSessionId(ctx)` (`index.ts:960-970`): the requester's own id, else `"unknown"`.
        let requester_session_id = self
            .host_services
            .get()
            .and_then(|s| s.session_id())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        // pi `getActiveAgentName(ctx) || … || "unknown"` (`index.ts:1284`). In cyrup's process-per-
        // subagent model the child IS its persona for its whole lifetime, so its active agent name is
        // the `CYRUP_SUBAGENT_AGENT_NAME` spawn anchor (the SAME var `extension/env.rs`
        // `resolve_agent_name_from_env` reads for the policy layers); absent/blank ⇒ `"unknown"`,
        // matching pi's `|| "unknown"` fallback. Display-only metadata in the parent prompt, never
        // part of the nonce binding.
        let requester_agent_name = crate::envx::var(cyrup_ext_subagents::AGENT_NAME_ENV_VAR)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let decision = crate::forwarding::wait_for_forwarded_approval(
            &self.agent_dir,
            &target,
            &requester_session_id,
            &requester_agent_name,
            message,
            opts.tool_call
                .map(|call| crate::forwarding::ForwardedToolCall {
                    id: call.id,
                    name: call.name,
                    input: call.input,
                }),
            self.timeout,
            &self.audit,
        )
        .await;
        AskOutcome::Decided(decision)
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

    // ---------------- PERM-030 sibling: `permission-dialog.ts` counts UTF-16 code units too
    //
    // RED before the fix. Every length in `compactPermissionPromptForSelect` is JS
    // `String.prototype.length` (`permission-dialog.ts:53,63,65,74`) — UTF-16 code units. This half
    // of the dialog kept `chars().count()` after PERM-030 fixed `gate.rs`, so an astral-plane
    // character moved BOTH the 2 200-unit threshold and the reported `omitted N characters`.

    #[test]
    fn compaction_threshold_counts_utf16_code_units() {
        // 1 100 emoji = 1 100 scalars but 2 200 UTF-16 units — exactly AT pi's cap, so pi does not
        // compact. `chars().count()` said 1 100, also under the cap, so this case agrees; add one
        // more emoji and pi is OVER (2 202) while `chars().count()` (1 101) is still far under.
        let at_cap = "\u{1F600}".repeat(1_100);
        assert_eq!(utf16_len(&at_cap), PERMISSION_DIALOG_MAX_VISIBLE_CHARACTERS);
        assert_eq!(
            compact_permission_prompt_for_select(&at_cap),
            at_cap,
            "at the cap: unchanged"
        );

        let over_cap = "\u{1F600}".repeat(1_101);
        assert_eq!(
            over_cap.chars().count(),
            1_101,
            "scalars stay far under the 2 200 cap"
        );
        assert!(utf16_len(&over_cap) > PERMISSION_DIALOG_MAX_VISIBLE_CHARACTERS);
        let out = compact_permission_prompt_for_select(&over_cap);
        assert_ne!(out, over_cap, "pi compacts here; the scalar count did not");
        assert!(out.contains("[Permission prompt compacted:"), "got {out}");
        assert!(
            utf16_len(&out) <= PERMISSION_DIALOG_MAX_VISIBLE_CHARACTERS,
            "the result must fit the cap in pi's own unit; got {} units",
            utf16_len(&out)
        );
    }

    #[test]
    fn slice_utf16_never_splits_a_surrogate_pair() {
        // 3 UTF-16 units requested out of "a😀b" keeps "a" + the whole emoji is NOT admissible
        // (that would be 3 units exactly) — check both boundaries.
        assert_eq!(slice_utf16("a\u{1F600}b", 3), "a\u{1F600}");
        // A cut landing INSIDE the pair backs up one unit rather than emitting a lone surrogate.
        assert_eq!(slice_utf16("a\u{1F600}b", 2), "a");
        assert_eq!(slice_utf16("abc", 10), "abc");
        assert_eq!(slice_utf16("abc", 0), "");
    }

    #[tokio::test]
    async fn noop_channel_never_allows() {
        let ch = NoOpAskChannel;
        let out = ch.confirm("t", "m", PromptOpts::default()).await;
        assert!(matches!(out, AskOutcome::NoLiveChannel));
    }

    /// A fake [`HostServices`] whose `select` always returns `None` (as if ESC/timeout fired),
    /// so `LocalAskChannel::confirm` always falls through to the catch-all branch
    /// (`permission-dialog.ts:155-158`).
    struct EscHostServices;

    impl HostServices for EscHostServices {
        fn select(
            &self,
            _title: &str,
            _options: &serde_json::Value,
            _opts: &DialogOptions,
        ) -> Option<String> {
            None
        }
        fn input(
            &self,
            _title: &str,
            _placeholder: Option<&str>,
            _opts: &DialogOptions,
        ) -> Option<String> {
            None
        }
    }

    /// A person who picks `answer` from whatever the dialog offers, and remembers what it offered.
    struct PicksHostServices {
        answer: &'static str,
        offered: std::sync::Mutex<Vec<String>>,
    }

    impl HostServices for PicksHostServices {
        fn select(
            &self,
            _title: &str,
            options: &serde_json::Value,
            _opts: &DialogOptions,
        ) -> Option<String> {
            let mut offered = self.offered.lock().unwrap();
            *offered = options
                .as_array()
                .unwrap()
                .iter()
                .map(|option| option.as_str().unwrap().to_string())
                .collect();
            Some(self.answer.to_string())
        }
    }

    async fn pick(
        answer: &'static str,
        offer_script_reject: bool,
    ) -> (Vec<String>, PermissionPromptDecision) {
        let services = Arc::new(PicksHostServices {
            answer,
            offered: std::sync::Mutex::new(Vec::new()),
        });
        let channel = LocalAskChannel::new(services.clone());
        let opts = PromptOpts {
            offer_script_reject,
            ..PromptOpts::default()
        };
        let AskOutcome::Decided(decision) = channel.confirm("t", "m", opts).await else {
            panic!("a local dialog always decides");
        };
        let offered = services.offered.lock().unwrap().clone();
        (offered, decision)
    }

    /// [CYRUP-DELTA] The dialog of a call another tool made adds "Reject All From This Script" to
    /// pi's four, and choosing it refuses the call and the script; a direct call's dialog is exactly
    /// pi's four, and a client that answers with the fifth anyway refuses that call only.
    #[tokio::test]
    async fn the_fifth_option_rejects_the_script_only_where_it_was_offered() {
        let (offered, decision) = pick(REJECT_SCRIPT_OPTION, true).await;
        assert_eq!(offered, PERMISSION_DIALOG_SCRIPT_OPTIONS);
        assert!(!decision.approved);
        assert!(decision.reject_script);
        assert_eq!(decision.state, PermissionDecisionState::Reject);
        assert_eq!(
            decision.denial_reason.as_deref(),
            Some(SCRIPT_REJECTED_REASON)
        );

        let (offered, decision) = pick(REJECT_OPTION, true).await;
        assert_eq!(offered, PERMISSION_DIALOG_SCRIPT_OPTIONS);
        assert!(
            !decision.approved && !decision.reject_script,
            "plain Reject refuses one call"
        );

        let (offered, decision) = pick(REJECT_SCRIPT_OPTION, false).await;
        assert_eq!(offered, PERMISSION_DIALOG_OPTIONS);
        assert!(
            !decision.approved && !decision.reject_script,
            "the fifth answer to a dialog that did not offer it is a plain refusal"
        );
    }

    /// The dialog names the call that it gates, so a client can show what the call does.
    #[tokio::test]
    async fn the_dialog_names_the_call_it_gates() {
        struct Notes(std::sync::Mutex<Vec<Option<DialogToolCall>>>);
        impl HostServices for Notes {
            fn select(
                &self,
                _prompt: &str,
                _items: &serde_json::Value,
                opts: &DialogOptions,
            ) -> Option<String> {
                self.0.lock().unwrap().push(opts.tool_call.clone());
                None
            }
        }
        let services = Arc::new(Notes(std::sync::Mutex::default()));
        let call = DialogToolCall {
            id: "call-1".to_string(),
            name: "bash".to_string(),
            input: serde_json::json!({"command": "ls"}),
            session: None,
        };
        let opts = PromptOpts {
            tool_call: Some(call.clone()),
            ..PromptOpts::default()
        };
        LocalAskChannel::new(services.clone())
            .confirm("t", "m", opts)
            .await;
        assert_eq!(*services.0.lock().unwrap(), [Some(call)]);
    }

    #[tokio::test]
    async fn local_channel_carries_timeout_denial_reason_on_fallback() {
        // pi `requestPermissionDecisionFromUi`'s fallback branch (`permission-dialog.ts:155-158`)
        // attaches `options.timeoutDenialReason` to the decision for ANY non-allow, non-reject-with-
        // reason outcome (plain Reject, ESC, or a real timeout) — not just a literal timeout. Before
        // the fix, `LocalAskChannel::confirm`'s catch-all hardcoded `denial_reason: None`, so this
        // would fail (`d.denial_reason` would be `None` instead of `Some(reason)`).
        let ch = LocalAskChannel::new(Arc::new(EscHostServices));
        let reason =
            "permission_timeout: forwarded permission prompt was not answered within 30 seconds.";
        let opts = PromptOpts {
            timeout: None,
            timeout_denial_reason: Some(reason.to_string()),
            ..PromptOpts::default()
        };
        let out = ch
            .confirm(
                "Permission Required (Subagent)",
                "run bash 'rm -rf /'?",
                opts,
            )
            .await;
        match out {
            AskOutcome::Decided(d) => {
                assert!(!d.approved);
                assert_eq!(d.state, PermissionDecisionState::Reject);
                assert_eq!(d.denial_reason.as_deref(), Some(reason));
            }
            AskOutcome::NoLiveChannel => panic!("LocalAskChannel always resolves to a decision"),
        }
    }

    #[tokio::test]
    async fn local_channel_fallback_omits_reason_when_none_configured() {
        // The complementary case: no `timeout_denial_reason` configured (e.g. a bare local ask) ⇒
        // pi's plain `{approved:false,state:"reject"}` with no `denialReason` at all.
        let ch = LocalAskChannel::new(Arc::new(EscHostServices));
        let out = ch
            .confirm(
                "Permission Required",
                "run bash 'rm -rf /'?",
                PromptOpts::default(),
            )
            .await;
        match out {
            AskOutcome::Decided(d) => {
                assert!(!d.approved);
                assert_eq!(d.state, PermissionDecisionState::Reject);
                assert_eq!(d.denial_reason, None);
            }
            AskOutcome::NoLiveChannel => panic!("LocalAskChannel always resolves to a decision"),
        }
    }

    /// A [`HostServices`] whose dialog stays open: `select` blocks its thread until `release` is
    /// signalled, answering "Allow Once" then. The wait is bounded so that a regression fails the
    /// assertion instead of hanging the suite.
    struct OpenDialog {
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        shown: std::sync::atomic::AtomicBool,
    }

    impl HostServices for OpenDialog {
        fn select(
            &self,
            _title: &str,
            _options: &serde_json::Value,
            _opts: &DialogOptions,
        ) -> Option<String> {
            self.shown.store(true, std::sync::atomic::Ordering::SeqCst);
            let release = self.release.lock().unwrap_or_else(|e| e.into_inner());
            let _ = release.recv_timeout(Duration::from_secs(3));
            Some("Allow Once".to_string())
        }
    }

    /// The permission prompt parks its caller while the dialog is open. `LiveHostServices` blocks
    /// the calling TASK for a dialog (`block_in_place` frees only the worker's other tasks), so a
    /// `confirm` that called it inline never returned `Pending`: nothing polling it could cancel it,
    /// and a `codemode` script whose nested call was waiting on the dialog ignored its own
    /// `timeout_ms` and its abort until a human answered. The runtime here is current-thread, where
    /// the difference is exact: the timer can only fire if `confirm` yields to it.
    #[tokio::test(flavor = "current_thread")]
    async fn confirm_yields_to_its_caller_while_the_dialog_is_open() {
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let dialog = Arc::new(OpenDialog {
            release: std::sync::Mutex::new(release_rx),
            shown: std::sync::atomic::AtomicBool::new(false),
        });
        let ch = LocalAskChannel::new(dialog.clone());

        let raced = tokio::time::timeout(
            Duration::from_millis(300),
            ch.confirm(
                "Permission Required",
                "run bash 'ls'?",
                PromptOpts::default(),
            ),
        )
        .await;
        // Let the dialog's thread go whatever the verdict, so it does not outlive the test.
        let _ = release_tx.send(());

        assert!(
            raced.is_err(),
            "confirm resolved while the dialog was still open: it blocked its caller"
        );
        assert!(
            dialog.shown.load(std::sync::atomic::Ordering::SeqCst),
            "the dialog was never opened, so the race above proved nothing"
        );
    }

    /// The answer still decides, now that it comes back from the blocking pool, and "Reject with
    /// Reason" still reaches its second dialog for the reason.
    #[tokio::test]
    async fn confirm_returns_the_answer_and_the_reason_from_the_dialog() {
        struct Answers {
            select: &'static str,
            reason: &'static str,
        }
        impl HostServices for Answers {
            fn select(
                &self,
                _title: &str,
                _options: &serde_json::Value,
                _opts: &DialogOptions,
            ) -> Option<String> {
                Some(self.select.to_string())
            }
            fn input(
                &self,
                _title: &str,
                _placeholder: Option<&str>,
                _opts: &DialogOptions,
            ) -> Option<String> {
                Some(self.reason.to_string())
            }
        }
        let decide = |select, reason| async move {
            let ch = LocalAskChannel::new(Arc::new(Answers { select, reason }));
            match ch.confirm("t", "m", PromptOpts::default()).await {
                AskOutcome::Decided(d) => d,
                AskOutcome::NoLiveChannel => {
                    panic!("LocalAskChannel always resolves to a decision")
                }
            }
        };

        let once = decide("Allow Once", "").await;
        assert!(once.approved);
        assert_eq!(once.state, PermissionDecisionState::Once);

        let always = decide("Allow Always", "").await;
        assert!(always.approved);
        assert_eq!(always.state, PermissionDecisionState::Always);

        let rejected = decide("Reject with Reason", "  too risky  ").await;
        assert!(!rejected.approved);
        assert_eq!(rejected.state, PermissionDecisionState::Reject);
        assert_eq!(rejected.denial_reason.as_deref(), Some("too risky"));
    }

    /// `CYRUP_SUBAGENT_PARENT_SESSION` pinned UNSET ⇒ null target ⇒ fail-closed deny
    /// (pi `index.ts:1000-1005` @v0.8.0), never a hang, never an allow.
    ///
    /// The runtime is CURRENT-THREAD and the pin is taken in this synchronous frame, which the
    /// [`crate::envx`] overlay requires: a pin is thread-local, so the body must never be resumed
    /// on a worker thread that cannot see it. Formerly this held `ext_config::env_lock` around an
    /// `unsafe { std::env::remove_var }`; that mutation is gone, so the lock is too.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn forwarding_channel_denies_when_no_parent_anchor() {
        let _pin = crate::envx::pin(cyrup_ext_subagents::PARENT_SESSION_ENV_VAR, None);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(forwarding_channel_denies_when_no_parent_anchor_body());
    }

    async fn forwarding_channel_denies_when_no_parent_anchor_body() {
        let dir = tempfile::tempdir().unwrap();
        let ch = ForwardingAskChannel::new(
            dir.path().to_path_buf(),
            Duration::from_millis(200),
            Arc::new(HostServicesSlot::new()),
            Arc::new(crate::logging::AuditTrail::detached(
                dir.path().join("logs"),
            )),
        );
        // The anchor is pinned UNSET by the caller's `envx::pin`, so an ambient value in the
        // developer's shell cannot leak in and no other test's thread can see the pin.
        let out = ch
            .confirm(
                "Permission Required",
                "run bash 'rm -rf /'?",
                PromptOpts::default(),
            )
            .await;
        match out {
            AskOutcome::Decided(d) => {
                assert!(!d.approved, "no parent anchor must fail-CLOSE to deny");
                assert_eq!(d.state, PermissionDecisionState::Denied);
            }
            AskOutcome::NoLiveChannel => {
                panic!("forwarding resolves a decision, never NoLiveChannel")
            }
        }
    }
}
