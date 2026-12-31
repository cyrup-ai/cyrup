//! The automatic compaction trigger.
//!
//! Pi `agent-session.ts:831,1811-1905,2078-2086`. The pre-send + post-run check that keeps a long
//! session inside its context window, the enable toggle, and the shared `is_compacting` view.
//! Manual `/compact` lives in [`super::compaction`].

use cyrup_agent::AgentMessage;
use cyrup_core::{AssistantMessage, Message};
use cyrup_ext::HostEvent;
use cyrup_provider::is_context_overflow;
use cyrup_session::compaction::{
    CompactionReason, CompactionSettings, Compactor, NoHooks, context_tokens_from_usage,
};
use cyrup_session::entry::{Entry, KnownEntry};

use crate::compact::DynSummarizer;
use crate::error::SessionServiceError;
use crate::event::{AgentSessionEvent, SummarizationRetrySource, raw_message_to_agent};

use super::AgentSession;
use super::compaction::{BeforeCompactOutcome, CompactionCancelGuard, compaction_reason_str};

/// When a front end wants a session compacted. It can only make that earlier than cyrup's own limit,
/// the context window without `compaction.reserveTokens`. With both, the lower one counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompactAt {
    /// At this share of the context window, 1 to 100.
    pub percent: Option<u8>,
    /// At this many tokens.
    pub tokens: Option<u64>,
}

impl CompactAt {
    /// The limit in tokens for a window of `window` tokens.
    fn limit(self, window: u64) -> u64 {
        let share = self.percent.map_or(window, |percent| {
            window.saturating_mul(u64::from(percent.min(100))) / 100
        });
        self.tokens.map_or(share, |tokens| tokens.min(share))
    }
}

impl AgentSession {
    /// Whether any compaction (manual / auto / branch-summary) is running (Pi `isCompacting`,
    /// agent-session.ts:831).
    pub fn is_compacting(&self) -> bool {
        Self::lock(&self.compaction_cancel).is_some()
            || Self::lock(&self.auto_compaction_cancel).is_some()
            || Self::lock(&self.branch_summary_cancel).is_some()
    }

    /// Whether auto-compaction is enabled (runtime override, else the settings default; Pi
    /// `autoCompactionEnabled`, agent-session.ts:2086).
    pub fn auto_compaction_enabled(&self) -> bool {
        Self::lock(&self.auto_compaction_override).unwrap_or(self.auto_compaction_enabled_default)
    }

    /// Toggle auto-compaction (Pi `setAutoCompactionEnabled`, agent-session.ts:2078).
    pub fn set_auto_compaction_enabled(&self, enabled: bool) {
        *Self::lock(&self.auto_compaction_override) = Some(enabled);
    }

    /// When the front end wants this session compacted, besides cyrup's own limit.
    pub fn compact_at(&self) -> CompactAt {
        *Self::lock(&self.compact_at)
    }

    /// Set [`Self::compact_at`]. The next check uses it, also in a run that is under way.
    pub fn set_compact_at(&self, at: CompactAt) {
        *Self::lock(&self.compact_at) = at;
    }

    /// How many tokens of context may be used before a compaction: the window without the reserve
    /// (Pi `shouldCompact`), or less when [`Self::compact_at`] says so.
    fn compaction_threshold(&self, window: u64, reserve_tokens: u32) -> u64 {
        self.compact_at()
            .limit(window)
            .min(window.saturating_sub(u64::from(reserve_tokens)))
    }

    /// [`Self::compaction_threshold`] for the model that answers now. `None` when automatic
    /// compaction is off, its settings are invalid, or the window is not known.
    pub(crate) async fn current_compaction_threshold(&self) -> Option<u64> {
        let settings = self.effective_compaction_settings().ok()?;
        let window = self.limits_model().await?.context_window;
        (settings.enabled && window > 0)
            .then(|| self.compaction_threshold(window, settings.reserve_tokens))
    }

    /// Check whether the given assistant turn requires compaction and run it (Pi `_checkCompaction`,
    /// agent-session.ts:1808-1898). Returns `true` when a compaction ran. `skip_aborted` skips a
    /// user-cancelled turn (post-run); the pre-send check passes `false` to catch aborted responses.
    pub async fn check_compaction(
        &self,
        assistant: &AssistantMessage,
        skip_aborted: bool,
    ) -> Result<bool, SessionServiceError> {
        // Pi's first statement is `const settings = this.settingsManager.getCompactionSettings(
        // this.model)` (`agent-session.ts:2604` @v0.87.1), ahead of the enable check — so an
        // invalid budget throws here even while auto-compaction is off (SESS-055).
        let settings = self.effective_compaction_settings()?;
        if !settings.enabled {
            return Ok(false);
        }
        if skip_aborted && assistant.stop_reason == cyrup_core::StopReason::Aborted {
            return Ok(false);
        }
        // Pi `_checkCompaction` reads `const contextWindow = this.model?.contextWindow ?? 0;`
        // (agent-session.ts:1960) — a modelless session has window 0, which `shouldCompact` and
        // `isContextOverflow` both treat as "unknown", so nothing triggers.
        //
        // Both the window and `same_model` come from pi's `_modelForMessage`
        // (`agent-session.ts:2949-2951` @v1.0.4: `const messageModel = this._modelForMessage(
        // message); const sameModel = messageModel !== undefined; const contextWindow =
        // (messageModel ?? this.model)?.contextWindow ?? 0;`), which under a virtual selection
        // resolves the PHYSICAL model that produced this turn. Comparing against the SELECTION
        // instead is wrong in both directions under a virtual selection: never equal for a real
        // response (so the overflow arm and the compact-and-retry path become unreachable) and
        // always equal for a routing-failure message, whose window would then be the virtual
        // model's declared 0.
        let message_model = self.model_for_message(assistant);
        let same_model = message_model.is_some();
        let window = match message_model.as_ref() {
            Some(m) => m.context_window,
            None => self
                .current_model()
                .as_ref()
                .map_or(0, |m| m.context_window),
        };

        // Stale-compaction-boundary guard (Pi agent-session.ts:1859-1864): skip all checks if this
        // assistant turn predates the latest compaction boundary, so a stale pre-compaction
        // usage/error does not retrigger compaction on the first prompt after a compaction.
        let compaction_ts = self.latest_compaction_ts().await;
        if let Some(boundary_ts) = compaction_ts
            && assistant.timestamp <= boundary_ts
        {
            return Ok(false);
        }

        // Case 1: overflow — a context-overflow error/usage on the SAME model compacts (no retry
        // for a completed answer; the overflow-recovery flag guards an infinite loop).
        if same_model && is_context_overflow(assistant, Some(window)) {
            let will_retry = assistant.stop_reason != cyrup_core::StopReason::Stop;
            if !will_retry {
                return self
                    .run_auto_compaction(CompactionReason::Overflow, false)
                    .await;
            }
            if *Self::lock(&self.overflow_recovery_attempted) {
                self.emit_compaction_failure(
                    CompactionReason::Overflow,
                    false,
                    Some(
                        "Context overflow recovery failed after one compact-and-retry attempt. \
                         Try reducing context or switching to a larger-context model."
                            .to_string(),
                    ),
                    false,
                )
                .await;
                return Ok(false);
            }
            *Self::lock(&self.overflow_recovery_attempted) = true;
            self.drop_trailing_assistant().await;
            let retry = self
                .run_auto_compaction(CompactionReason::Overflow, will_retry)
                .await?;
            // pi `const retry = await this._runAutoCompaction("overflow", willRetry); if (retry)
            // this._failedResponse = assistantMessage;` (`agent-session.ts:3030-3031`). The retried
            // request is then routed as `Retry` and the router is handed THIS response as `failed`
            // — without the stash it would be routed as `User`, which upstream's own comment rules
            // out ("Compaction may fold the prompt into the summary, so the retry is not a new user
            // turn").
            if retry {
                self.stash_failed_response(assistant);
            }
            return Ok(retry);
        }

        // Case 2: threshold — the context is getting large (Pi agent-session.ts:1900-1927). Prefer the
        // assistant turn's OWN reported usage; only for an error / all-zero-usage message fall back to
        // estimating from the live context, with a post-compaction-usage verification so a kept
        // pre-compaction usage (stale, reflecting the old larger context) cannot falsely trigger.
        let direct_context_tokens = context_tokens_from_usage(&assistant.usage);
        // SESS-052 — pi tests for an admitted `context_edit` FIRST, ahead of both the direct-usage
        // read and the error/zero fallback (`agent-session.ts:2703-2712` @v0.87.1):
        //
        // ```ts
        // const hasContextEdits = projection.entries.some((e) => e.sourceEntry.type === "context_edit");
        // if (hasContextEdits) contextTokens = estimateProjectedContextTokens(projection, branch).tokens;
        // else if (stopReason === "error" || directContextTokens === 0) { … }
        // else contextTokens = directContextTokens;
        // ```
        //
        // The precedence is the point: `assistantMessage.usage` is a reading of the context the
        // provider was sent, so once an edit has omitted or shrunk part of that context the reading
        // over-reports it — and the assistant carrying it is healthy, so without this arm the
        // error/zero fallback never runs either. pi's own `_omitRecoveryAttempt`
        // (`agent-session.ts:1015-1031`) appends a `null` edit for every abandoned attempt, so this
        // is the default path on any session that has recovered from a retry or an overflow, not an
        // extension-only one. Reporting the stale pre-edit number auto-compacts early.
        let has_context_edits = {
            let mgr = self.manager.lock().await;
            mgr.context_entries()
                .iter()
                .any(|e| matches!(e, Entry::Known(KnownEntry::ContextEdit { .. })))
        };
        let context_tokens: u32 = if has_context_edits {
            self.manager
                .lock()
                .await
                .projected_context_estimate()
                .tokens
        } else if assistant.stop_reason == cyrup_core::StopReason::Error
            || direct_context_tokens == 0
        {
            // SESS-028 — the estimate basis is the RAW `AgentMessage` transcript, not the
            // `convertToLlm`-flattened projection. pi reads `this.agent.state.messages`
            // (`agent-session.ts:2020-2021` @v0.83.0), an `AgentMessage[]` that keeps the
            // `bashExecution`/`branchSummary`/`compactionSummary`/`custom` roles intact.
            //
            // `self.messages()` is the flattened view: it renders summary wrappers into text
            // (over-counting them) and DROPS `excludeFromContext` bash messages that pi's raw
            // context still counts. Both errors are in the estimate that decides whether to
            // compact, so this fallback fired at a different context size than upstream — and
            // `Compactor::should_compact` next door already estimated over the raw basis
            // correctly, so the two disagreed inside one crate.
            // `raw_context_messages()` is `build_context_raw()` — `buildSessionContext(pathEntries)
            // .messages` (`session-manager.ts:389-403`), the same basis `Compactor::should_compact`
            // uses. It stands in for pi's `this.agent.state.messages`, and since SESS-043 that is
            // an equality rather than an approximation on every path that re-seeds the transcript:
            // the three re-seed sites now assign this exact list. It stays the basis (rather than
            // reading the agent back) because a live cyrup session ALSO appends its own
            // `!`-execution results straight onto the transcript as `AgentMessage::Custom`
            // (`record_bash_result`), which the session file — and therefore this projection —
            // holds as the authoritative copy.
            let messages = self.raw_context_messages().await;
            let estimate = cyrup_session::compaction::estimate_context_tokens_raw(&messages);
            let Some(last_usage_index) = estimate.last_usage_index else {
                return Ok(false); // No usage data at all.
            };
            // If the usage source predates the compaction boundary, its tokens are stale.
            if let (
                Some(boundary_ts),
                Some(cyrup_session::agent_message::AgentMessage::Core(Message::Assistant(
                    usage_msg,
                ))),
            ) = (compaction_ts, messages.get(last_usage_index))
                && usage_msg.timestamp <= boundary_ts
            {
                return Ok(false);
            }
            estimate.tokens
        } else {
            direct_context_tokens
        };
        // Pi `shouldCompact`: contextTokens > contextWindow − reserveTokens (compaction.ts).
        let threshold = self.compaction_threshold(window, settings.reserve_tokens);
        if u64::from(context_tokens) > threshold {
            return self
                .run_auto_compaction(CompactionReason::Threshold, false)
                .await;
        }
        Ok(false)
    }

    /// The unix-ms timestamp of the latest `compaction` entry on the current branch, or `None`
    /// (Pi `getLatestCompactionEntry(this.sessionManager.getBranch())`, agent-session.ts:1859).
    async fn latest_compaction_ts(&self) -> Option<i64> {
        let guard = self.manager.lock().await;
        guard
            .branch_path(None)
            .into_iter()
            .rev()
            .find_map(|e| match e {
                cyrup_session::Entry::Known(cyrup_session::KnownEntry::Compaction {
                    base, ..
                }) => Some(cyrup_session::context::parse_entry_ts(&base.timestamp)),
                _ => None,
            })
    }

    /// Run an auto-compaction with its own abort controller + events (Pi `_runAutoCompaction`,
    /// agent-session.ts:1905-2076). Mirrors [`Self::compact`]'s dance but tagged with the auto
    /// `reason` and tracked under `auto_compaction_cancel` so `is_compacting`/`abort_compaction`
    /// observe it.
    async fn run_auto_compaction(
        &self,
        reason: CompactionReason,
        will_retry: bool,
    ) -> Result<bool, SessionServiceError> {
        // Pi reads `getCompactionSettings(model)` BEFORE its `try` (`agent-session.ts:2749`
        // @v0.87.1), so an invalid budget escapes to the caller with no `compaction_start` /
        // `compaction_end` pair (SESS-055).
        let settings = self.effective_compaction_settings()?;
        // Pi's FIRST statement inside the try is `if (!this.model) { return false; }`
        // (agent-session.ts:2052-2054) — before `_emit({type:"compaction_start"})` (`:2072`) and
        // before `started = true`, so a modelless session emits NEITHER `compaction_start` nor
        // `compaction_end`; it just declines. The check therefore sits ahead of the emit here too.
        // (Unreachable in practice: `check_compaction`'s window is 0 with no model, so neither the
        // overflow nor the threshold arm fires — but pi guards it and so do we.)
        //
        // SESS-DEFECT-2: only the SELECTION's presence is checked here. The ROUTE is taken below,
        // after the `session_before_compact` hook and only when this path actually summarizes —
        // pi routes inside `_runDefaultCompaction` (`agent-session.ts:2704-2727`), reached only
        // from the `else` arm of `if (extensionCompaction)` (`:3140-3156`). Routing up here made a
        // `direct`-refusing router break an extension-supplied auto-compaction and turned a
        // nothing-to-compact check into a routing failure.
        if self.current_model().is_none() {
            return Ok(false);
        }
        // Compute the REAL preparation BEFORE the extension hook (L4 gap #5) — the ONLY
        // preparation. [`Compactor::prepare`]'s body is inlined for the same reason as in
        // [`Self::compact`]: the `Compactor`'s summarizer needs the routed model, and the route is
        // not taken until after the hook. `prepare` is `Compactor::cache`'s only reader and the
        // `Compactor` is built fresh per compaction, so the empty cache passed here is the one it
        // always had.
        //
        // SESS-050 — and BEFORE `compaction_start`, as pi orders it: `const preparation =
        // prepareCompaction(...); if (!preparation) { return false; }`, and only then the abort
        // controller, `started = true` and the `compaction_start` emit (`_runAutoCompaction`,
        // `agent-session.ts:3110-3119` @v1.1.0). A branch with nothing to compact is no
        // compaction at all — no start, no end, and so no `session_compact_failed`, which pi emits
        // only `if (started)` (`:3215`). cyrup used to open with the start and close it with an
        // empty `compaction_end`.
        let token_cache = cyrup_session::compaction::TokenCache::default();
        let prepared = {
            let guard = self.manager.lock().await;
            let path: Vec<cyrup_session::entry::Entry> =
                guard.branch_path(None).into_iter().cloned().collect();
            cyrup_session::compaction::prepare_compaction(&path, &token_cache, &settings)
                .map(|prep| (prep, path))
        };
        let Some((prep, branch_entries)) = prepared else {
            return Ok(false);
        };
        let cancel = self.session_cancel.child_token();
        // Same guard as the manual path — an auto compaction runs on the spawned `drive_run` task,
        // but `check_compaction` is also awaited from `prepare` on the CALLER's future
        // (`:1199`), which a racing caller can drop.
        let mut cancel_slot =
            CompactionCancelGuard::install(self, &self.auto_compaction_cancel, cancel.clone());
        self.fanout_emit(AgentSessionEvent::CompactionStart { reason })
            .await;

        // session_before_compact ext hook: veto OR compaction override, against the real preparation
        // (agent-session.ts:1980-1990).
        let external_override = match self
            .emit_before_compact(&prep, &branch_entries, None, reason, will_retry, &cancel)
            .await
        {
            BeforeCompactOutcome::Cancel => {
                cancel_slot.clear();
                // Pi agent-session.ts:1984-1990: a cancelling handler emits aborted:true, willRetry:false.
                self.emit_compaction_failure(reason, true, None, false)
                    .await;
                return Ok(false);
            }
            BeforeCompactOutcome::Proceed(ov) => ov,
        };

        // THE ROUTE — pi `_getSummarizationRequestAuth` inside `_runDefaultCompaction`
        // (`agent-session.ts:560-581`, `:2704-2727` @v1.0.4), reached from the auto path's own
        // `else` arm at `:3140-3156`. Once per compaction, not once per summarization CALL, which
        // is what upstream's suite pins (one `direct` route sizing two summary calls). With an
        // extension-supplied compaction there is no model call, so there is no route — and `model`
        // is then the SELECTION, which is what upstream hands down on both arms and which
        // `Compactor::finish_compaction`'s override arm never reads.
        //
        // `[CYRUP-DELTA]` placement of the FAILURE, unchanged in kind by this move but now
        // narrower: a routing failure escapes after `compaction_start` was emitted, so it goes
        // through the reason-tagged `compaction_end` below rather than out of the function bare.
        // pi `fromExtension = true` once a handler supplies `result.compaction` (`:3139-3142`).
        let from_extension = external_override.is_some();
        let (model, summary_level) = if from_extension {
            // A selection cleared since the check above: the compaction started, so it ends the way
            // the `Ok(None)` arm below ends one, with its `compaction_end` and
            // `session_compact_failed`, rather than leaving the `compaction_start` open.
            let Some(selected) = self.current_model() else {
                cancel_slot.clear();
                self.emit_compaction_failure(reason, false, None, from_extension)
                    .await;
                return Ok(false);
            };
            (selected, self.thinking_level().await)
        } else {
            match self.summarization_model().await {
                Ok(Some(pair)) => pair,
                // A selection cleared since the check above: pi's `if (!model) return false`.
                Ok(None) => {
                    cancel_slot.clear();
                    self.emit_compaction_failure(reason, false, None, false)
                        .await;
                    return Ok(false);
                }
                Err(err) => {
                    cancel_slot.clear();
                    let error_message = if reason == CompactionReason::Overflow {
                        Some(format!("Context overflow recovery failed: {err}"))
                    } else {
                        Some(format!("Auto-compaction failed: {err}"))
                    };
                    self.emit_compaction_failure(reason, false, error_message, false)
                        .await;
                    return Ok(false);
                }
            }
        };

        // Pi: `this._summarizationRetryCallbacks({ source: "compaction", reason })` — the LIVE
        // threshold/overflow reason, not a literal (agent-session.ts:2133).
        let (retry_observer, retry_rx) =
            crate::compact::summarization_retry_channel(SummarizationRetrySource::Compaction {
                reason,
            });
        let retry_pump = self.spawn_event_pump(retry_rx);
        let summarizer = DynSummarizer::new(
            self.provider.current(),
            model.clone(),
            self.summarization_retry(),
        )
        .with_observer(retry_observer);
        // Pi threads the session thinking level into every compaction summarization call
        // (`agent-session.ts:1855,2129`); `summarization_reasoning` applies the `model.reasoning`
        // gate before it reaches the request.
        let compactor = Compactor::new(summarizer, NoHooks).with_thinking(summary_level);

        let mut guard = self.manager.lock().await;
        let result = compactor
            .run_compaction_prepared(
                &mut guard,
                &model,
                &settings,
                reason,
                None,
                will_retry,
                &prep,
                branch_entries,
                external_override,
                cancel,
            )
            .await;
        // Pi agent-session.ts:2045: estimate the rebuilt context for the result payload. Hoisted
        // out of the `Ok(Some(_))` arm (as `compact` already does) so the manager guard is released
        // on ONE path, before the retry queue is flushed.
        // SESS-043 — the RAW projection, which is both the estimate basis below AND the transcript
        // pi re-seeds from (`this.agent.state.messages = sessionContext.messages`). It used to be
        // `build_context()`, the `convertToLlm`-flattened twin.
        let compacted_raw = guard.build_context_raw();
        // Pi measures `estimatedTokensAfter` over the RAW `AgentMessage` context, NOT the
        // `convertToLlm`-flattened one: `estimateMessagesTokens(sessionContext.messages)`
        // (agent-session.ts:1876 manual / :2157 auto) sums `estimateTokens` (compaction.ts:266-300)
        // over `buildSessionContext().messages`, and that list is
        // `buildContextEntries().flatMap(sessionEntryToContextMessages)` with every role intact
        // (session-manager.ts:461-469 composed with :383-408). So a retained `compactionSummary`
        // costs `summary.length/4` with NO wrapper prose, and an `excludeFromContext` (`!!`) bash
        // execution still costs `(command.length + output.length)/4`.
        //
        // Measuring `compacted_ctx` instead billed the ~107-char COMPACTION_SUMMARY wrapper that
        // `push_as_message` adds (cyrup-session/src/context.rs:16-18) — ~27 tokens, and a compacted
        // context ALWAYS leads with one — while silently dropping every `excludeFromContext` bash
        // entry, which `AgentMessage::push_llm` removes at the LLM boundary. It also disagreed with
        // `tokens_before` on the SAME `compaction_end` event, which `prepare_compaction` already
        // computes over the raw projection (cyrup-session/src/compaction/prepare.rs).
        let estimated_tokens_after: u64 = u64::from(
            compacted_raw
                .iter()
                .map(cyrup_session::compaction::tokens::estimate_agent_message)
                .fold(0u32, u32::saturating_add),
        );
        drop(guard);
        // Close the retry queue (the compactor owns the emitter) and flush it — with the manager
        // guard already released — so every `summarization_retry_*` lands BEFORE `compaction_end`.
        drop(compactor);
        let _ = retry_pump.await;
        match result {
            Ok(Some(entry)) => {
                cancel_slot.clear();
                // SEAM-112 — the re-seed is on the SUCCESS PATH ONLY. pi runs
                // `appendCompaction(...)` → `this.agent.state.messages = sessionContext.messages;`
                // at `agent-session.ts:2275-2280`, AFTER the `signal.aborted` early-return at
                // `:2260-2275`, so a cancelled / declined / failed auto-compaction leaves
                // `agent.state.messages` exactly as the run found it.
                //
                // cyrup ran it unconditionally, before `match result`, which mattered most on the
                // path that reaches here: `check_compaction` (`session/auto_compaction.rs:78`) calls
                // `drop_trailing_assistant` (`session/retry.rs:140`) to strip the overflow response
                // from the agent transcript BEFORE compacting, but that response was already
                // persisted on `message_end`, so an aborted or erroring compaction re-seeded it
                // straight back out of the session file — the exact state `Agent::continue_run`
                // rejects with `ContinueFromAssistant`.
                //
                // pi `agent-session.ts:2280`: re-seed the AGENT's in-memory transcript from the
                // compacted context. `appendCompaction` only writes the JSONL entry — this
                // assignment is what actually shrinks the next request.
                //
                // Without it auto-compaction reported success while the very next turn still
                // shipped the ENTIRE pre-compaction history to the provider: zero token reduction,
                // full cost. Overflow recovery was worse than useless — `check_compaction` set
                // `overflow_recovery_attempted`, `continue_run()` resent the unchanged context, it
                // overflowed again, and the one-shot latch reported "Try reducing context or
                // switching to a larger-context model", blaming the model for a compaction that had
                // never taken effect.
                //
                // SESS-043 — seeded from the RAW projection. Folding `build_context().messages`
                // through `core_message_to_agent` produced a transcript of a different LENGTH and
                // different roles from pi's: `convertToLlm` DROPS every `excludeFromContext` (`!!`)
                // bash message and rewrites each summary into wrapper prose, so pi's
                // `messages.slice(0, -1)` arithmetic (`agent-session.ts:2008`, `:2188`, `:2703`)
                // and every agent-state token estimate ran over a different list.
                let compacted_messages: Vec<AgentMessage> =
                    compacted_raw.iter().map(raw_message_to_agent).collect();
                self.agent.set_messages(compacted_messages).await;
                let cr = crate::state::CompactionResult {
                    summary: entry.summary.clone(),
                    first_kept_entry_id: entry.first_kept_entry_id.to_string(),
                    tokens_before: entry.tokens_before,
                    estimated_tokens_after: Some(estimated_tokens_after),
                    // SEAM-034: pi's `usage?` (compaction.ts:93) — the token spend of the
                    // summarization call(s), already recorded on the compaction entry.
                    usage: entry.usage.clone(),
                    details: entry.details.clone(),
                };
                let notify_cancel = self.session_cancel.child_token();
                self.services
                    .ext_host
                    .dispatcher()
                    .dispatch_notify(
                        &HostEvent::SessionCompact {
                            compaction_entry: serde_json::to_value(&entry)
                                .unwrap_or(serde_json::Value::Null),
                            from_extension: entry.from_hook,
                            reason: compaction_reason_str(reason).to_string(),
                            will_retry,
                        },
                        &notify_cancel,
                    )
                    .await;
                // Pi agent-session.ts:2069: result present, aborted:false, carries the run's willRetry.
                self.fanout_emit(AgentSessionEvent::CompactionEnd {
                    reason,
                    result: Some(cr),
                    aborted: false,
                    will_retry,
                    error_message: None,
                })
                .await;
                // SEAM-112 — pi `agent-session.ts:2307-2317`, positioned exactly here (after the
                // `compaction_end` emit, before the `return true`), with upstream's own reasoning:
                // "The overflow response was persisted on message_end before _checkCompaction()
                // removed it from agent state. Rebuilding state from the new compaction can restore
                // that kept entry, leaving an assistant as the final message. agent.continue()
                // rejects that state, so remove the retriable error or truncated-length response
                // again before continuing the interrupted turn."
                //
                // Concretely on cyrup's side: `check_compaction` (`session/auto_compaction.rs:78`)
                // calls `drop_trailing_assistant` (`session/retry.rs:140`), then this run's re-seed
                // above pulls the SAME response back out of the session file (it was written on
                // `message_end`). Without this re-drop `handle_post_agent_run`
                // (`session/run.rs:235-237`) returns `true`, `Agent::continue_run`
                // (`cyrup-agent/src/agent/lifecycle.rs:209`, `cyrup-agent/src/loop_fn.rs:200`
                // and `:280`) sees a trailing assistant with both queues empty and returns
                // `ContinueFromAssistant`, and `drive_run` (`session/run.rs`) logs it and stops —
                // overflow recovery compacts and never retries.
                //
                // The predicate is pi's exact one — `stopReason === "error" || === "length"` — and
                // is deliberately NARROWER than [`Self::drop_trailing_assistant`]'s "any trailing
                // assistant", which would also swallow a legitimately-completed `Stop`/`ToolUse`
                // turn that the compaction happened to leave last. The predicate IS the
                // narrowness; both go through the same locked `pop_trailing_assistant_if`.
                if will_retry {
                    let _ = self.agent.pop_trailing_assistant_if(|a| {
                        matches!(
                            a.stop_reason,
                            cyrup_core::StopReason::Error | cyrup_core::StopReason::Length
                        )
                    });
                }
                Ok(true)
            }
            Ok(None) => {
                cancel_slot.clear();
                self.emit_compaction_failure(reason, false, None, from_extension)
                    .await;
                Ok(false)
            }
            Err(e) => {
                cancel_slot.clear();
                let aborted = matches!(e, cyrup_session::compaction::CompactionError::Aborted);
                // Pi agent-session.ts:2083-2097: on a non-abort failure, emit the reason-tagged
                // recovery/auto-compaction error message; an abort emits no errorMessage.
                let error_message = if aborted {
                    None
                } else if reason == CompactionReason::Overflow {
                    Some(format!("Context overflow recovery failed: {e}"))
                } else {
                    Some(format!("Auto-compaction failed: {e}"))
                };
                self.emit_compaction_failure(reason, aborted, error_message, from_extension)
                    .await;
                // Pi's `catch` ends in `return false` for an abort and a failure alike
                // (`agent-session.ts:2873-2896` @v0.87.1): a failed summary is reported through
                // `compaction_end.errorMessage` and never thrown, so neither the pre-prompt check
                // (which would refuse the prompt) nor the post-run check (which would stop the
                // loop) sees it. The settings read above is the only throw (SESS-055).
                Ok(false)
            }
        }
    }

    /// Pi `_compactBeforeNextAssistantResponse` (agent-session.ts:587-605 @v0.87.1), the threshold
    /// check that runs at EVERY turn boundary inside a run rather than only after `agent_end`.
    ///
    /// SEAM-126 — [`Self::check_compaction`] is reached from `handle_post_agent_run` (after
    /// `agent_end`) and from the pre-send path, so a run whose own tool results grow the context
    /// past the threshold mid-loop kept driving turn after turn against a context nothing was
    /// shrinking. pi added this in v0.84.4 (#8782) for exactly that case.
    ///
    /// Returns `Some(rebuilt context)` when a compaction ran, for the caller to stamp onto the
    /// turn's `TurnUpdate::context`; `None` when nothing was needed.
    ///
    /// The estimate basis differs from [`Self::check_compaction`]'s preferred path on purpose:
    /// `check_compaction` reads the assistant turn's OWN reported `usage` first (pi's
    /// `directContextTokens`) and only estimates as a fallback, whereas this boundary has no fresh
    /// assistant message of its own to read and goes straight to
    /// `estimateProjectedContextTokens(projection, branch)` — pi's exact expression at `:596`.
    ///
    /// CORRECTION (SESS-052, round 3). Two earlier claims here were both wrong at v0.87.1, and the
    /// pair of them is what made the call site below look inert:
    ///
    /// * "it always estimates … no usage read" — `estimateProjectedContextTokens`
    ///   (`core/compaction/compaction.ts:249-283` @v0.87.1) DOES read usage: it anchors on
    ///   `estimateContextTokens(projection.messages)` and RETURNS that anchored estimate unchanged
    ///   whenever `usageEntryIndex > latestInvalidatingEntryIndex`. It falls back to the pure
    ///   per-message sum only when a `context_edit`/`compaction` post-dates the entry the anchor came
    ///   from. So the difference from `check_compaction` is *whose* usage is consulted — the
    ///   projection's newest valid assistant rather than this turn's — not whether any is.
    /// * "the basis is the raw `AgentMessage` transcript (SESS-028)" — the basis is now the
    ///   branch-entry pair `(projection, branch)`, via
    ///   [`cyrup_session::SessionManager::projected_context_estimate`], because the invalidation scan
    ///   needs the branch entries and a bare message slice cannot carry them. SESS-028's raw-transcript
    ///   basis still describes `check_compaction`'s error/zero fallback, which is where that row lives.
    pub(crate) async fn compact_before_next_assistant_response(
        &self,
    ) -> Result<Option<Vec<cyrup_agent::AgentMessage>>, SessionServiceError> {
        // pi: `getCompactionSettings(model)` first — it THROWS on an invalid budget, which fails
        // the run through the agent's `handleRunFailure` (SESS-055) — then `!model ||
        // model.contextWindow <= 0` → no compaction, and the settings carry the enable flag
        // (`:588-595`).
        let settings = self.effective_compaction_settings()?;
        if !settings.enabled {
            return Ok(None);
        }
        // pi `if (!model || isVirtualModel(model) || !this._exceedsCompactionThreshold(model,
        // projection)) return ...` (`agent-session.ts:768-770` @v1.0.4), with its own comment: "A
        // virtual selection is checked in prepareRequest, against the model the request is routed
        // to." The settings read above still happens first, so an invalid budget still throws
        // (SESS-055), exactly as it does upstream.
        //
        // Without this the between-turns check would run against the VIRTUAL model's declared
        // window — 0 by default — and `window.saturating_sub(reserve)` would make the threshold 0,
        // so every single turn would auto-compact. It is also the half that stops this check and
        // [`Self::compact_before_routed_request`] double-firing.
        if self.selection_is_virtual() {
            return Ok(None);
        }
        let window = {
            self.current_model()
                .as_ref()
                .map_or(0, |m| m.context_window)
        };
        if window == 0 {
            return Ok(None);
        }
        // SESS-052 — pi reads `estimateProjectedContextTokens(projection, branch)` here
        // (`agent-session.ts:596` @v0.87.1), which discards the provider-usage anchor when a
        // `context_edit` or `compaction` post-dates the entry that anchor came from.
        let estimate = self.manager.lock().await.projected_context_estimate();
        // pi `shouldCompact`: contextTokens > contextWindow − reserveTokens
        // (core/compaction/compaction.ts:289 @v0.87.1 — the file moved into a `compaction/`
        // subdirectory since this row was filed).
        let threshold = self.compaction_threshold(window, settings.reserve_tokens);
        if u64::from(estimate.tokens) <= threshold {
            return Ok(None);
        }
        // `await this._runAutoCompaction("threshold", false)` (`:602`): a failed summary is its own
        // `return false`, so the only thing that can escape it is the settings throw — which, like
        // the one above, fails the run.
        if !self
            .run_auto_compaction(CompactionReason::Threshold, false)
            .await?
        {
            return Ok(None);
        }
        Ok(Some(
            self.raw_context_messages()
                .await
                .iter()
                .map(raw_message_to_agent)
                .collect(),
        ))
    }

    /// The threshold check for a request a virtual selection just ROUTED — pi
    /// `_exceedsCompactionThreshold(route.model, projection)` followed by
    /// `_runAutoCompaction("threshold", false)` inside the routing step
    /// (`agent-session.ts:754-762`, `:824-829` @v1.0.4).
    ///
    /// This is the other half of the pair whose first half is
    /// [`Self::compact_before_next_assistant_response`]'s virtual early return: under a virtual
    /// selection the window that matters is not the selection's (0 by default) but the one of the
    /// model THIS request is going to, and that is only known once the router has answered.
    ///
    /// Returns the replacement transcript when a compaction ran, so the caller can hand it to the
    /// loop as `RequestUpdate::context` — pi re-runs its `prepare()` for exactly that
    /// (`:828`). The ROUTE IS NOT RE-ASKED: upstream's own comment is "The route stands: the router
    /// already decided this request."
    ///
    /// The settings still come from the SELECTION, not from the routed model — pi passes
    /// `this.model` to `getCompactionSettings` at every call site (`:760`, `:2763`, `:2938`,
    /// `:3085`), so a `compaction.modelOverrides` entry written for `router/auto` applies while the
    /// window comes from the physical model.
    ///
    /// # Errors
    ///
    /// Only the settings throw (SESS-055); a failed summary is its own `false`, as upstream.
    pub(crate) async fn compact_before_routed_request(
        &self,
        routed: &cyrup_provider::Model,
    ) -> Result<Option<Vec<cyrup_agent::AgentMessage>>, SessionServiceError> {
        let settings = self.effective_compaction_settings()?;
        if !settings.enabled {
            return Ok(None);
        }
        // pi `if (model.contextWindow <= 0) return false;` (`:755`) — an unknown window never
        // triggers.
        if routed.context_window == 0 {
            return Ok(None);
        }
        let estimate = self.manager.lock().await.projected_context_estimate();
        let threshold = self.compaction_threshold(routed.context_window, settings.reserve_tokens);
        if u64::from(estimate.tokens) <= threshold {
            return Ok(None);
        }
        if !self
            .run_auto_compaction(CompactionReason::Threshold, false)
            .await?
        {
            return Ok(None);
        }
        Ok(Some(
            self.raw_context_messages()
                .await
                .iter()
                .map(raw_message_to_agent)
                .collect(),
        ))
    }

    /// The auto-compaction settings for the ACTIVE model: the enable flag is the runtime toggle
    /// (else `compaction.enabled`), the budgets are [`Self::compaction_settings_for_model`].
    fn effective_compaction_settings(&self) -> Result<CompactionSettings, SessionServiceError> {
        Ok(CompactionSettings {
            enabled: self.auto_compaction_enabled(),
            ..self.compaction_settings_for_model()?
        })
    }

    /// Pi `settingsManager.getCompactionSettings(this.model)` (`settings-manager.ts:895-907`
    /// @v0.87.1), read fresh at every compaction call site as pi does: `reserveTokens` and
    /// `keepRecentTokens` resolve through `compaction.modelOverrides["provider/modelId"]` for the
    /// session's current model, then the ordinary setting, then the default (SESS-055). An invalid
    /// value is pi's thrown `Error`, as [`SessionServiceError::CompactionSetting`].
    pub(crate) fn compaction_settings_for_model(
        &self,
    ) -> Result<CompactionSettings, SessionServiceError> {
        let model = self.current_model();
        let key = model.as_ref().map(|m| (m.provider.as_str(), m.id.as_str()));
        let resolved = self
            .services
            .settings
            .effective()
            .compaction_settings(key)
            .map_err(SessionServiceError::CompactionSetting)?;
        let to_u32 = |v: i64| u32::try_from(v.max(0)).unwrap_or(u32::MAX);
        Ok(CompactionSettings {
            enabled: resolved.enabled,
            reserve_tokens: to_u32(resolved.reserve_tokens),
            keep_recent_tokens: to_u32(resolved.keep_recent_tokens),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::CompactAt;

    #[test]
    fn the_lower_of_a_share_and_a_number_counts() {
        let limit = |percent, tokens, window| CompactAt { percent, tokens }.limit(window);
        assert_eq!(limit(None, None, 200_000), 200_000);
        assert_eq!(limit(Some(80), None, 200_000), 160_000);
        assert_eq!(limit(Some(80), Some(225_000), 200_000), 160_000);
        assert_eq!(limit(Some(80), Some(225_000), 1_000_000), 225_000);
    }
}
