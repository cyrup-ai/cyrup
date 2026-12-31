//! Serializable read-only state views the RPC/print front-ends snapshot (arch-11 §3.1; the
//! `state.rs` module arch-11 §2.1 prescribes). These mirror Pi's `getSessionStats`
//! (agent-session.ts:3112, interface at :260-277), the `state` getter (agent-session.ts:861), and
//! `getContextUsage` (agent-session.ts:3164) — none of which mutate the session.

use cyrup_core::{AssistantMessage, Content, Message, Usage};
use cyrup_session::agent_message::AgentMessage;
use cyrup_session::entry::{Entry, KnownEntry};

/// Aggregate session statistics (Pi `SessionStats`, agent-session.ts:260-277).
///
/// SEAM-031 — this is a byte-level port of Pi's interface, field for field:
/// ```text
/// interface SessionStats {
///     sessionFile: string | undefined;
///     sessionId: string;
///     userMessages: number;
///     assistantMessages: number;
///     toolCalls: number;
///     toolResults: number;
///     totalMessages: number;
///     tokens: { input; output; cacheRead; cacheWrite; total };
///     cost: number;
///     contextUsage?: ContextUsage;
/// }
/// ```
/// cyrup previously answered `get_session_stats` with a cyrup-invented object
/// (`{messageCount,userMessageCount,assistantMessageCount,toolResultCount,inputTokens,outputTokens,
/// cacheTokens}`) — not one key of which a Pi-contract client can read — computed from the
/// LLM-flattened, **post-compaction** context. Pi's docstring (agent-session.ts:3107-3111) is
/// explicit that the aggregation runs over ALL session entries "including history that was compacted
/// away, so token/cost totals reflect what was actually billed across the session"; recomputing from
/// the rebuilt context silently DROPPED the reported spend at every compaction.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStats {
    /// The on-disk session file, absent for an in-memory session (Pi `sessionFile: string |
    /// undefined`, which `JSON.stringify` omits when undefined).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_file: Option<String>,
    pub session_id: String,
    pub user_messages: usize,
    pub assistant_messages: usize,
    /// `toolCall` content blocks across all assistant messages (Pi agent-session.ts:3140-3143).
    pub tool_calls: usize,
    pub tool_results: usize,
    /// Every `message` entry, whatever its role (Pi `totalMessages`, agent-session.ts:3126).
    pub total_messages: usize,
    pub tokens: StatsTokens,
    /// Summed `usage.cost.total` (Pi `addUsageToTotals`, usage-totals.ts:22-28).
    pub cost: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<StatsContextUsage>,
}

/// The `tokens` sub-object of [`SessionStats`] (Pi agent-session.ts:268-274). `cacheRead` and
/// `cacheWrite` are separate — cyrup used to collapse them into one `cacheTokens`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsTokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// `input + output + cacheRead + cacheWrite` (Pi agent-session.ts:3157).
    pub total: u64,
}

/// The optional `contextUsage` sub-object of [`SessionStats`], in Pi's shape (`ContextUsage`,
/// extensions/types.ts:288-294): `{tokens: number|null, contextWindow: number, percent: number|null}`.
///
/// Deliberately NOT the same type as this module's [`ContextUsage`], which is cyrup's own
/// `{usedTokens, contextWindow, fraction}` shape and is what `get_state`, the TUI footer and the
/// guest `ctx.getContextUsage()` capability read. Converging those onto Pi's spelling is a separate
/// divergence; this type exists so the `get_session_stats` wire is Pi-shaped today.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StatsContextUsage {
    /// `null` when the occupied-token count is unknown (Pi returns `tokens: null` right after a
    /// compaction, before the next LLM response, agent-session.ts:3188).
    pub tokens: Option<u64>,
    pub context_window: u64,
    /// Percentage (0-100) of the window, `null` whenever `tokens` is (Pi agent-session.ts:3201).
    pub percent: Option<f64>,
}

/// What fills the context, in estimated tokens ([`crate::AgentSession::context_breakdown`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextBreakdown {
    /// The window of the model that answers now; 0 when it is not known.
    pub context_window: u64,
    /// Above this many tokens the session is compacted by itself; `null` when it never is.
    pub compact_at: Option<u64>,
    /// The system prompt, with skills, context files and the client's instructions.
    pub instructions: u64,
    /// The declarations of all tools that belong to no MCP server.
    pub tools: u64,
    /// The declarations of the tools of each MCP server, in the order of its first tool.
    pub servers: Vec<ServerTokens>,
    /// The conversation, or its summary and what came after it.
    pub messages: u64,
}

/// One MCP server in a [`ContextBreakdown`].
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerTokens {
    pub name: String,
    pub tokens: u64,
    /// How many tools it has in the request.
    pub tools: usize,
}

impl SessionStats {
    /// Compute the stats from ALL session entries (Pi `getSessionStats`, agent-session.ts:3112-3161).
    ///
    /// Walks `sessionManager.getEntries()`, not the rebuilt LLM context, and folds
    /// `branch_summary`/`compaction` `usage` back in (agent-session.ts:3120-3122) so a compaction
    /// does not erase the tokens it already billed.
    pub fn from_entries(
        entries: &[Entry],
        session_id: String,
        session_file: Option<String>,
        context_usage: Option<StatsContextUsage>,
    ) -> Self {
        let mut s = Self {
            session_id,
            session_file,
            context_usage,
            ..Self::default()
        };
        for entry in entries {
            let Entry::Known(known) = entry else { continue };
            match known {
                // `if ((entry.type === "branch_summary" || entry.type === "compaction") &&
                // entry.usage) addUsageToTotals(...)` — counted even though the entry is not a
                // message, because the summarization call spent real tokens (agent-session.ts:3120).
                KnownEntry::Compaction { usage, .. } | KnownEntry::BranchSummary { usage, .. } => {
                    if let Some(u) = usage {
                        s.add_usage(u);
                    }
                }
                // `if (entry.type === "usage") addUsageToTotals(usageTotals, entry.usage);`
                // (pi `modes/interactive/components/footer.ts:125-126` @v1.0.4). A cache-warm
                // request spends real tokens on a real model, so it belongs in the footer's
                // cumulative totals and in `/session`'s Tokens rows — the clause area 07's ledger
                // struck as owned by SESS-051. Not a message, so it moves no message counter.
                KnownEntry::Usage { usage, .. } => s.add_usage(usage),
                // `if (entry.type !== "message") continue;` (agent-session.ts:3123).
                KnownEntry::Message { message, .. } => {
                    s.total_messages += 1;
                    match message {
                        AgentMessage::Core(Message::User { .. }) => s.user_messages += 1,
                        AgentMessage::Core(Message::ToolResult { usage, .. }) => {
                            s.tool_results += 1;
                            if let Some(u) = usage {
                                s.add_usage(u);
                            }
                        }
                        AgentMessage::Core(Message::Assistant(a)) => {
                            s.assistant_messages += 1;
                            s.tool_calls += a
                                .content
                                .iter()
                                .filter(|c| matches!(c, Content::ToolCall { .. }))
                                .count();
                            s.add_usage(&a.usage);
                        }
                        // `bashExecution`/`custom`/`branchSummary`/`compactionSummary` roles count
                        // toward `totalMessages` and nothing else — Pi's role switch has no arm for
                        // them either (agent-session.ts:3127-3145).
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        s.tokens.total =
            s.tokens.input + s.tokens.output + s.tokens.cache_read + s.tokens.cache_write;
        s
    }

    /// Pi `addUsageToTotals` (usage-totals.ts:22-28).
    fn add_usage(&mut self, u: &Usage) {
        self.tokens.input += u.input;
        self.tokens.output += u.output;
        self.tokens.cache_read += u.cache_read;
        self.tokens.cache_write += u.cache_write;
        self.cost += u.cost.total;
    }
}

/// One row of the `/session` cost breakdown (Pi `UsageCostBreakdownEntry`,
/// `core/usage-totals.ts:30-34` @v0.83.0). PROV-036.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCostBreakdownEntry {
    /// `${provider}/${responseModel ?? model}` for attributable assistant usage, or the literal
    /// `Tools/summaries` bucket (Pi `:44`, `:47`, `:50`).
    pub key: String,
    pub cost: f64,
    /// `input + output + cacheRead + cacheWrite` (Pi `:66`).
    pub tokens: u64,
}

/// The literal bucket name pi gives usage it cannot attribute to a model (`usage-totals.ts:47`,
/// `:50`). It is a user-visible string and is byte-identical on purpose.
pub const TOOLS_SUMMARIES_KEY: &str = "Tools/summaries";

/// Group attributable assistant usage by model, and everything else into one bucket — 1:1 with pi
/// `getUsageCostBreakdown` (`core/usage-totals.ts:37-70` @v0.83.0). PROV-036.
///
/// Three details are load-bearing and all three are upstream's:
///
/// * the key is `provider/responseModel ?? model` (`:44`), so an OpenRouter `auto` route is
///   attributed to the model it actually RESOLVED to, not the one that was asked for;
/// * `toolResult` usage, branch summaries and compactions land in [`TOOLS_SUMMARIES_KEY`]
///   (`:46-52`) — "so the breakdown reconciles with the session total", which is why the bucket has
///   a name rather than being dropped; and
/// * rows with neither cost nor tokens are filtered out and the rest sort by cost DESCENDING
///   (`:68-69`).
///
/// The totals this sums are the same ones [`SessionStats::add_usage`] sums, so
/// `breakdown.iter().map(|e| e.cost).sum()` equals `SessionStats::cost` exactly.
pub fn usage_cost_breakdown(entries: &[Entry]) -> Vec<UsageCostBreakdownEntry> {
    use std::collections::BTreeMap;

    // Insertion-ordered, because the final `sort` is by cost and a stable sort must not reorder
    // equal-cost rows differently from upstream's `Map` iteration order.
    let mut order: Vec<String> = Vec::new();
    let mut totals: BTreeMap<String, (u64, f64)> = BTreeMap::new();
    let mut add = |key: String, usage: &Usage| {
        let slot = totals.entry(key.clone()).or_insert_with(|| {
            order.push(key);
            (0, 0.0)
        });
        slot.0 += usage.input + usage.output + usage.cache_read + usage.cache_write;
        slot.1 += usage.cost.total;
    };

    for entry in entries {
        let Entry::Known(known) = entry else { continue };
        match known {
            // `entry.type === "message" && entry.message.role === "assistant"` (`:43-45`).
            KnownEntry::Message {
                message: AgentMessage::Core(Message::Assistant(a)),
                ..
            } => {
                let model = a.response_model.as_deref().unwrap_or(a.model.as_str());
                add(format!("{}/{model}", a.provider.as_str()), &a.usage);
            }
            // `role === "toolResult" && entry.message.usage` (`:46-48`) — the `&& usage` half
            // matters: a toolResult with no usage contributes no bucket at all.
            KnownEntry::Message {
                message: AgentMessage::Core(Message::ToolResult { usage: Some(u), .. }),
                ..
            } => {
                add(TOOLS_SUMMARIES_KEY.to_string(), u);
            }
            // `(branch_summary || compaction) && entry.usage` (`:49-51`).
            KnownEntry::Compaction { usage: Some(u), .. }
            | KnownEntry::BranchSummary { usage: Some(u), .. } => {
                add(TOOLS_SUMMARIES_KEY.to_string(), u);
            }
            // `else if (entry.type === "usage") { key = `${entry.provider}/${entry.model}`;
            // usage = entry.usage; }` (`usage-totals.ts:70-72` @v1.0.4) — attributed to the warm's
            // OWN model, NOT the `Tools/summaries` bucket the two arms above use. A warm is a real
            // request to a real model; bucketing it with tool results would hide which model's
            // cache is being paid to stay warm, which is the whole point of the breakdown.
            KnownEntry::Usage {
                provider,
                model,
                usage,
                ..
            } => {
                add(format!("{}/{}", provider.as_str(), model.as_str()), usage);
            }
            _ => {}
        }
    }

    let mut rows: Vec<UsageCostBreakdownEntry> = order
        .into_iter()
        .filter_map(|key| {
            let (tokens, cost) = *totals.get(&key)?;
            // `.filter((entry) => entry.cost > 0 || entry.tokens > 0)` (`:68`).
            (cost > 0.0 || tokens > 0).then_some(UsageCostBreakdownEntry { key, cost, tokens })
        })
        .collect();
    // `.sort((a, b) => b.cost - a.cost)` (`:69`) — descending by cost. `sort_by` is stable, which
    // is what `Array.prototype.sort` is too, so equal-cost rows keep insertion order on both sides.
    rows.sort_by(|a, b| {
        b.cost
            .partial_cmp(&a.cost)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    rows
}

/// Project session entries onto the two facts `cyrup_provider::cache_stats` reads — the mechanical
/// adapter its module doc prescribes, so PROV-035's scan can run over a real session. PROV-035.
///
/// `Compaction`/`BranchSummary` are pi's resets (`cache-stats.ts:110-115`); an assistant message is
/// a settled turn; everything else — user messages, tool results, settings entries — is ignored and
/// specifically NOT a reset.
pub fn cache_scan_entries(
    entries: &[Entry],
) -> Vec<cyrup_provider::cache_stats::CacheScanEntry<'_>> {
    use cyrup_provider::cache_stats::CacheScanEntry;
    entries
        .iter()
        .map(|entry| match entry {
            Entry::Known(KnownEntry::Compaction { .. } | KnownEntry::BranchSummary { .. }) => {
                CacheScanEntry::Reset
            }
            Entry::Known(KnownEntry::Message {
                message: AgentMessage::Core(Message::Assistant(a)),
                ..
            }) => CacheScanEntry::Assistant(a),
            // pi's third scan arm (`cache-stats.ts:120-130` @v1.0.4): a `cache_warm` usage entry
            // REFRESHED the cache, so it becomes the previous request the next turn is compared
            // against. Falling through to `Other` here is what makes the next assistant turn — the
            // one the warm bought a cheap cache read for — report a full cache miss.
            //
            // A usage entry of any OTHER kind is `Other`, matching pi's `entry.kind ===
            // "cache_warm"` guard: only a warm is known to have re-sent the whole prompt.
            Entry::Known(KnownEntry::Usage {
                kind,
                provider,
                model,
                usage,
                base,
                ..
            }) if kind == "cache_warm" => CacheScanEntry::CacheWarm {
                prompt_tokens: usage.input + usage.cache_read + usage.cache_write,
                model_key: format!("{}/{}", provider.as_str(), model.as_str()),
                // `Date.parse(entry.timestamp)` — the same parse every other timestamp on this
                // path goes through.
                timestamp: cyrup_session::context::parse_entry_ts(&base.timestamp),
            },
            _ => CacheScanEntry::Other,
        })
        .collect()
}

/// How many `thinking_dropped` input transformations the API reported for `message` (pi
/// `InteractiveMode.countDroppedThinkingBlocks`, `interactive-mode.ts:3985-3998` @v0.87.1): the
/// sum, over every `anthropic_input_transformations` diagnostic, of the `details.transformations`
/// entries whose `type` is `"thinking_dropped"`. A diagnostic of another type, or one whose
/// `details.transformations` is not an array, contributes nothing.
#[must_use]
pub fn dropped_thinking_blocks(message: &AssistantMessage) -> usize {
    message
        .diagnostics
        .iter()
        .flatten()
        .filter(|d| d.r#type == "anthropic_input_transformations")
        .filter_map(|d| d.details.as_ref()?.get("transformations")?.as_array())
        .flatten()
        .filter(|t| t.get("type").and_then(serde_json::Value::as_str) == Some("thinking_dropped"))
        .count()
}

/// `(previous, current)` dropped-thinking-block counts over the LAST TWO assistant messages on
/// `branch` (root to leaf), for the TUI-117 transcript warning. `previous` is `0` when only one
/// assistant message exists; both are `0` when there is none.
///
/// **Why the last two and not "last" versus the live message.** Pi's `maybeShowThinkingDropNotice`
/// compares the finishing message against the branch's last assistant entry, and notes
/// *"message_end reaches the UI before the current message is persisted, so the branch's last
/// assistant message is the previous response"* (`interactive-mode.ts:4010-4011`). cyrup persists
/// FIRST and fans the event out after (see `AgentSession::last_cache_miss`), so the finishing
/// message IS the last assistant entry and the previous response is the one before it. Taking the
/// last entry as "previous" would compare a message against itself and the warning could never
/// fire.
#[must_use]
pub fn thinking_drop_counts(branch: &[&Entry]) -> (usize, usize) {
    let mut assistants = branch.iter().rev().filter_map(|entry| match entry {
        Entry::Known(KnownEntry::Message {
            message: AgentMessage::Core(Message::Assistant(a)),
            ..
        }) => Some(dropped_thinking_blocks(a)),
        _ => None,
    });
    let current = assistants.next().unwrap_or(0);
    let previous = assistants.next().unwrap_or(0);
    (previous, current)
}

/// Context-window occupancy derived from the most recent assistant turn (Pi `getContextUsage`,
/// agent-session.ts:2977): what the footer renders as "tokens used / window".
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextUsage {
    /// Tokens occupying the window after the last turn (input + cache + output of that turn).
    pub used_tokens: u64,
    /// The active model's context window.
    pub context_window: u64,
    /// `used_tokens / context_window` (0 when the window is unknown).
    ///
    /// **Unclamped, and may exceed `1.0`.** Pi computes `const percent = (estimate.tokens /
    /// contextWindow) * 100` with no cap (agent-session.ts:3211) and the footer prints it verbatim
    /// (`footer.ts:151`), so an over-budget context reads e.g. `112.3%` in `error` red. Clamping to
    /// `[0, 1]` here made every overflow look like a tidy 100%, hiding the one number that tells a
    /// user a compaction is overdue. The only consumer is
    /// [`AgentSession::stats_context_usage`](crate::AgentSession::stats_context_usage), which
    /// multiplies it by 100 to build pi's `ContextUsage.percent`.
    pub fraction: f64,
}

impl ContextUsage {
    /// Build from the last assistant message's usage + the model's context window.
    pub fn from_last_assistant(last: Option<&AssistantMessage>, context_window: u64) -> Self {
        let used = last
            .map(|a| a.usage.input + a.usage.cache_read + a.usage.cache_write + a.usage.output)
            .unwrap_or(0);
        let fraction = if context_window == 0 {
            0.0
        } else {
            used as f64 / context_window as f64
        };
        Self {
            used_tokens: used,
            context_window,
            fraction,
        }
    }
}

/// The outcome of a compaction (Pi `CompactionResult`, agent-session.ts:1751-1757). Returned by
/// [`crate::AgentSession::compact`] and surfaced on the `compaction_end` event.
///
/// No `Eq`: `usage` (SEAM-034) carries `f64` cost fields, so only `PartialEq` is derivable — which
/// is also all any caller uses.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactionResult {
    pub summary: String,
    pub first_kept_entry_id: String,
    pub tokens_before: u64,
    /// Estimated token count of the rebuilt (post-compaction) context.
    ///
    /// `Option` to match pi's `estimatedTokensAfter?` (`core/compaction/compaction.ts:92`
    /// @v0.83.0), elided when absent so the key is missing rather than `null`. SEAM-034.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_tokens_after: Option<u64>,
    /// *"Usage from the LLM call(s) that generated this summary, if available"* — pi's own comment
    /// on `usage?: Usage` (`core/compaction/compaction.ts:93` @v0.83.0), on the wire at
    /// `modes/rpc/rpc-types.ts:171`. On a split turn pi records the SUM via `combineUsage`
    /// (`compaction.ts:99`); cyrup takes the value the compaction ENTRY already carries
    /// (`cyrup-session/src/entry.rs`'s `usage: Option<Usage>`), which is that same total.
    ///
    /// Without it a cost-tracking RPC client under-reported every compaction even though the
    /// session totals (SEAM-031) include it. Elided when absent, so existing goldens stay
    /// byte-identical. SEAM-034.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<cyrup_core::Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

/// A serializable snapshot of the live session for RPC `get_state` (Pi `state` getter,
/// agent-session.ts:753). Read-only; carries no handles.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStateView {
    pub session_id: String,
    pub cwd: String,
    /// `None` on a modelless session — pi's `RpcSessionState.model` is `Model | undefined`
    /// (rpc-types.ts:95) because `AgentSession.model` is (agent-session.ts:866-868). SEAM-075.
    pub provider: Option<String>,
    pub model: Option<String>,
    pub session_name: Option<String>,
    pub is_streaming: bool,
    pub message_count: usize,
    pub pending_message_count: usize,
    pub stats: SessionStats,
    pub context_usage: ContextUsage,
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod prov036_tests {
    use super::*;
    use cyrup_core::{Cost, EntryId, ProviderId, StopReason};
    use cyrup_session::entry::EntryBase;

    fn base(id: &str) -> EntryBase {
        EntryBase {
            id: EntryId::from(id),
            parent_id: None,
            timestamp: "2026-08-15T00:00:00.000Z".to_string(),
            extra: serde_json::Map::new(),
        }
    }

    fn usage(input: u64, output: u64, cost: f64) -> Usage {
        Usage {
            input,
            output,
            cost: Cost {
                total: cost,
                ..Cost::default()
            },
            ..Usage::default()
        }
    }

    fn assistant(
        id: &str,
        provider: &str,
        model: &str,
        response_model: Option<&str>,
        u: Usage,
    ) -> Entry {
        let mut a = AssistantMessage::errored(
            ProviderId::from(provider),
            model,
            None,
            StopReason::Stop,
            "",
        );
        a.error_message = None;
        a.stop_reason = StopReason::Stop;
        a.response_model = response_model.map(str::to_string);
        a.usage = u;
        Entry::Known(KnownEntry::Message {
            base: base(id),
            message: AgentMessage::Core(Message::Assistant(a)),
        })
    }

    /// PROV-036 — the breakdown attributes by `provider/responseModel ?? model`, buckets
    /// unattributable spend under the literal `Tools/summaries`, sorts by cost descending, and sums
    /// to `SessionStats::cost` exactly.
    ///
    /// **Red before the fix:** `grep -rn 'usage_cost_breakdown|UsageCostBreakdown' crates` returned
    /// ZERO — the function did not exist, so this did not compile. `/session` showed one cost total
    /// and a user who switched models could not see which one spent the money.
    #[test]
    fn prov036_breakdown_keys_attribute_sort_and_reconcile() {
        let entries = vec![
            // Two turns on the same model coalesce into one row.
            assistant(
                "a1",
                "anthropic",
                "claude-sonnet-5",
                None,
                usage(100, 10, 0.10),
            ),
            assistant(
                "a2",
                "anthropic",
                "claude-sonnet-5",
                None,
                usage(200, 20, 0.20),
            ),
            // An OpenRouter `auto` route: attributed to what it RESOLVED to (usage-totals.ts:44),
            // never to the requested id.
            assistant(
                "a3",
                "openrouter",
                "auto",
                Some("anthropic/claude-sonnet-4.5"),
                usage(400, 40, 0.31),
            ),
            // Compaction usage is real spend with no model to attribute it to.
            Entry::Known(KnownEntry::Compaction {
                base: base("c1"),
                summary: "s".to_string(),
                first_kept_entry_id: None,
                tokens_before: 0,
                details: None,
                usage: Some(usage(50, 5, 0.05)),
                from_hook: None,
                system_message: None,
            }),
            // As is a branch summary.
            Entry::Known(KnownEntry::BranchSummary {
                base: base("b1"),
                from_id: EntryId::from("a1"),
                summary: "s".to_string(),
                details: None,
                usage: Some(usage(10, 1, 0.01)),
                from_hook: None,
            }),
        ];

        let rows = usage_cost_breakdown(&entries);
        let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "openrouter/anthropic/claude-sonnet-4.5",
                "anthropic/claude-sonnet-5",
                TOOLS_SUMMARIES_KEY,
            ],
            "sorted by cost DESCENDING (usage-totals.ts:69); the auto route is keyed by its \
             RESOLVED model (`:44`) and the two unattributable entries share one bucket (`:47`,`:50`)"
        );
        assert_eq!(rows.len(), 3);
        assert!((rows[0].cost - 0.31).abs() < 1e-9);
        assert!(
            (rows[1].cost - 0.30).abs() < 1e-9,
            "two turns on one model coalesce"
        );
        assert!(
            (rows[2].cost - 0.06).abs() < 1e-9,
            "compaction + branch summary share the bucket"
        );
        assert_eq!(
            rows[1].tokens, 330,
            "input+output+cacheRead+cacheWrite (usage-totals.ts:66)"
        );

        // "so the breakdown reconciles with the session total" — pi's own comment at
        // `interactive-mode.ts:5663-5664`. This is the property that comment asserts.
        let stats = SessionStats::from_entries(&entries, "sid".to_string(), None, None);
        let summed: f64 = rows.iter().map(|r| r.cost).sum();
        assert!(
            (summed - stats.cost).abs() < 1e-9,
            "breakdown {summed} must reconcile with SessionStats::cost {}",
            stats.cost
        );
    }

    /// PROV-036 — a single-model session yields ONE row, which is what makes pi's
    /// `usageBreakdown.length > 1` render guard (`interactive-mode.ts:5699`) suppress the block.
    /// Also pins the `cost > 0 || tokens > 0` filter (`usage-totals.ts:68`): a zero-usage assistant
    /// contributes no row at all rather than a `$0.000` line.
    #[test]
    fn prov036_single_model_and_zero_usage_produce_no_extra_rows() {
        let one = vec![assistant("a1", "anthropic", "m", None, usage(10, 1, 0.01))];
        assert_eq!(usage_cost_breakdown(&one).len(), 1);

        let none = vec![assistant("a1", "anthropic", "m", None, usage(0, 0, 0.0))];
        assert!(
            usage_cost_breakdown(&none).is_empty(),
            "usage-totals.ts:68 filters rows with neither cost nor tokens"
        );
    }

    /// PROV-035 — the scan adapter really distinguishes pi's three entry classes. A compaction is a
    /// RESET (`cache-stats.ts:110-115`) and a tool result is NOT, which is the difference between
    /// "the context legitimately changed" and "we re-billed a prefix we already paid for".
    ///
    /// **Red before the fix:** `cache_scan_entries` did not exist and `cyrup_provider`'s
    /// `compute_cache_waste` had no caller anywhere in the workspace, so no session could be
    /// scanned at all — PROV-035's recorded residual.
    #[test]
    fn prov035_cache_scan_entries_maps_resets_assistants_and_ignores_the_rest() {
        use cyrup_provider::cache_stats::CacheScanEntry;
        let entries = vec![
            assistant("a1", "anthropic", "m", None, usage(10, 1, 0.01)),
            Entry::Known(KnownEntry::Compaction {
                base: base("c1"),
                summary: "s".to_string(),
                first_kept_entry_id: None,
                tokens_before: 0,
                details: None,
                usage: None,
                from_hook: None,
                system_message: None,
            }),
            Entry::Known(KnownEntry::Message {
                base: base("u1"),
                message: AgentMessage::Core(Message::User {
                    content: Vec::new(),
                    timestamp: 0,
                }),
            }),
        ];
        let scan = cache_scan_entries(&entries);
        assert!(matches!(scan[0], CacheScanEntry::Assistant(_)));
        assert!(
            matches!(scan[1], CacheScanEntry::Reset),
            "a compaction resets the scan"
        );
        assert!(
            matches!(scan[2], CacheScanEntry::Other),
            "a user message is ignored and specifically NOT a reset"
        );
    }

    /// An assistant entry whose MESSAGE timestamp is set — `detect_miss` reads
    /// `message.timestamp` for `idle_ms`, which the `assistant` helper above leaves at 0.
    fn assistant_at(id: &str, model: &str, u: Usage, ts: i64) -> Entry {
        let e = assistant(id, "anthropic", model, None, u);
        let Entry::Known(KnownEntry::Message {
            base,
            message: AgentMessage::Core(Message::Assistant(mut a)),
        }) = e
        else {
            panic!("assistant() builds an assistant message entry");
        };
        a.timestamp = ts;
        Entry::Known(KnownEntry::Message {
            base,
            message: AgentMessage::Core(Message::Assistant(a)),
        })
    }

    /// A `cache_warm` `usage` entry, as the warmer persists one.
    fn warm(id: &str, provider: &str, model: &str, u: Usage) -> Entry {
        Entry::Known(KnownEntry::Usage {
            base: base(id),
            kind: "cache_warm".to_string(),
            provider: ProviderId::from(provider),
            model: model.into(),
            usage: u,
            note: None,
        })
    }

    /// A usage entry of some OTHER kind — pi's scan arm is guarded on `kind === "cache_warm"`.
    fn other_usage(id: &str, u: Usage) -> Entry {
        Entry::Known(KnownEntry::Usage {
            base: base(id),
            kind: "something_else".to_string(),
            provider: ProviderId::from("anthropic"),
            model: "m".into(),
            usage: u,
            note: None,
        })
    }

    fn prompt_usage(cache_read: u64, output: u64, cost: f64) -> Usage {
        Usage {
            cache_read,
            output,
            cost: Cost {
                total: cost,
                ..Cost::default()
            },
            ..Usage::default()
        }
    }

    /// SESS-051 — a warm's tokens and cost reach `SessionStats` (pi `footer.ts:125-126`
    /// @v1.0.4: `if (entry.type === "usage") addUsageToTotals(usageTotals, entry.usage);`) and the
    /// breakdown attributes them to the warm's OWN `provider/model`, not the `Tools/summaries`
    /// bucket (pi `usage-totals.ts:70-72`). The breakdown still reconciles with
    /// `SessionStats::cost`.
    ///
    /// **Red-proved** twice, and in both cases this was the only test that failed:
    /// * deleting the `KnownEntry::Usage` arm from `SessionStats::from_entries`, restoring the
    ///   `_ => {}` catch-all → FAILED (the warm's 42000 cache-read tokens and its cost vanished),
    ///   and the reconciliation assertion ALSO failed, because the breakdown row survived while
    ///   `stats.cost` did not — exactly the silent divergence this pair of arms exists to prevent;
    /// * routing the breakdown row to `TOOLS_SUMMARIES_KEY` instead of `{provider}/{model}` →
    ///   FAILED on the key assertion.
    #[test]
    fn sess051_a_warm_counts_in_stats_and_is_attributed_to_its_own_model() {
        let entries = vec![
            assistant(
                "a1",
                "anthropic",
                "claude-sonnet-5",
                None,
                usage(100, 10, 0.10),
            ),
            warm(
                "w1",
                "anthropic",
                "claude-sonnet-5",
                prompt_usage(42_000, 1, 0.0126),
            ),
        ];

        let stats = SessionStats::from_entries(&entries, "sid".to_string(), None, None);
        assert_eq!(
            stats.tokens.cache_read, 42_000,
            "the warm's cache-read tokens belong in the footer totals"
        );
        assert!(
            (stats.cost - 0.112_6).abs() < 1e-9,
            "the warm's cost belongs in the session cost: {}",
            stats.cost
        );
        // A warm is not a message: it moves no message counter.
        assert_eq!(stats.total_messages, 1);
        assert_eq!(stats.assistant_messages, 1);

        let rows = usage_cost_breakdown(&entries);
        assert_eq!(rows.len(), 1, "same provider/model coalesces into one row");
        assert_eq!(rows[0].key, "anthropic/claude-sonnet-5");
        assert!(
            !rows.iter().any(|r| r.key == TOOLS_SUMMARIES_KEY),
            "a warm is a real request to a real model, not unattributable spend"
        );
        let summed: f64 = rows.iter().map(|r| r.cost).sum();
        assert!(
            (summed - stats.cost).abs() < 1e-9,
            "breakdown {summed} must reconcile with SessionStats::cost {}",
            stats.cost
        );
    }

    /// SESS-051 — the three facts [`CacheScanEntry::CacheWarm`] carries all have to be the WARM's
    /// own, because pi's third scan arm (`cache-stats.ts:120-130` @v1.0.4) replaces `prev` outright:
    ///
    /// * `reported_cache: true` — a warm PROVES the provider caches, so a later zero-cache turn is
    ///   a real total miss. Without the arm `prev` is the earlier no-cache turn, whose
    ///   `reportedCache` is false, and `detectMiss` returns `undefined` (`:62-66`): the miss is
    ///   silently not counted at all.
    /// * `timestamp` — `idleMs` is measured from the WARM, which is what last refreshed the cache,
    ///   not from the assistant turn before it.
    /// * `model_key` — `modelChanged` compares against the warm's `${provider}/${model}`.
    ///
    /// The session is: a no-cache turn on a provider that reports nothing, a warm, then a turn that
    /// re-billed its whole 42k prompt. With the arm the miss is counted and attributed; without it
    /// the whole miss disappears.
    ///
    /// **Red-proved** by disabling the arm (`if kind == "cache_warm" && false`, so the entry falls
    /// to `CacheScanEntry::Other`): FAILED on the shape assertion AND, with that assertion removed
    /// too, on `miss_count` — `0` instead of `1`, the re-billed 42k prompt going unreported. Also
    /// **red-proved** by hardcoding `timestamp: 0` in the arm (`idle_ms` became the whole epoch) and
    /// by hardcoding `model_key: String::new()` (`model_changed` flipped to `true`).
    #[test]
    fn sess051_a_warm_is_the_previous_request_for_the_cache_waste_scan() {
        use cyrup_provider::cache_stats::CacheScanEntry;

        const T_WARM: &str = "2026-10-08T00:05:00.000Z";
        let warm_ms = cyrup_session::context::parse_entry_ts(T_WARM);
        // The re-billing turn, two minutes after the warm.
        let turn_ms = warm_ms + 120_000;

        // A provider that reports NO cache activity on either real turn.
        let no_cache_first = Usage {
            input: 1_000,
            output: 5,
            ..Usage::default()
        };
        let rebilled = Usage {
            input: 42_000,
            output: 5,
            ..Usage::default()
        };

        let warm_entry = Entry::Known(KnownEntry::Usage {
            base: EntryBase {
                id: EntryId::from("w1"),
                parent_id: None,
                timestamp: T_WARM.to_string(),
                extra: serde_json::Map::new(),
            },
            kind: "cache_warm".to_string(),
            provider: ProviderId::from("anthropic"),
            model: "claude-sonnet-5".into(),
            usage: prompt_usage(42_000, 1, 0.0126),
            note: None,
        });

        let with_warm = vec![
            assistant_at("a1", "claude-sonnet-5", no_cache_first.clone(), 0),
            warm_entry,
            assistant_at("a2", "claude-sonnet-5", rebilled.clone(), turn_ms),
        ];

        let scan = cache_scan_entries(&with_warm);
        assert!(
            matches!(
                &scan[1],
                CacheScanEntry::CacheWarm {
                    prompt_tokens: 42_000,
                    model_key,
                    timestamp,
                } if model_key == "anthropic/claude-sonnet-5" && *timestamp == warm_ms
            ),
            "a cache_warm usage entry is the scan's third arm, not `Other`: {:?}",
            scan[1]
        );

        let models = cyrup_provider::cache_stats::NoPrices;
        let misses = cyrup_provider::cache_stats::collect_cache_misses(&scan, &models);
        assert_eq!(
            misses.len(),
            1,
            "the warm proved the provider caches, so the re-billed turn IS a counted miss"
        );
        let miss = misses[&2];
        assert_eq!(miss.missed_tokens, 42_000);
        assert_eq!(
            miss.idle_ms, 120_000,
            "idle is measured from the WARM, the thing that last refreshed the cache"
        );
        assert!(
            !miss.model_changed,
            "the warm ran on the same model, so this is not a model switch"
        );

        // Without the warm, `prev` is the first turn, whose `reportedCache` is false — pi's
        // `detectMiss` bails at `:62-66` and the whole 42k re-bill goes UNREPORTED.
        let without = vec![
            assistant_at("a1", "claude-sonnet-5", no_cache_first, 0),
            assistant_at("a2", "claude-sonnet-5", rebilled, turn_ms),
        ];
        assert_eq!(
            cyrup_provider::cache_stats::compute_cache_waste(
                &cache_scan_entries(&without),
                &models
            )
            .miss_count,
            0,
            "a provider that never reported caching gives the scan nothing to go on"
        );

        // A usage entry of any OTHER kind stays `Other`: only a warm is known to have re-sent the
        // whole prompt, which is pi's `entry.kind === "cache_warm"` guard.
        let other = vec![other_usage("o1", prompt_usage(42_000, 1, 0.0126))];
        assert!(matches!(
            cache_scan_entries(&other)[0],
            CacheScanEntry::Other
        ));
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tui117_tests {
    use super::*;
    use cyrup_core::{
        AssistantMessageDiagnostic, ProviderId, StopReason, append_assistant_message_diagnostic,
    };
    use cyrup_session::SessionManager;
    use serde_json::json;

    /// An assistant message carrying `dropped` `thinking_dropped` transformations (and one
    /// unrelated transformation, which must not be counted).
    fn assistant(dropped: usize) -> Message {
        let mut a = AssistantMessage::errored(
            ProviderId::from("anthropic"),
            "m",
            None,
            StopReason::Stop,
            "",
        );
        a.error_message = None;
        a.stop_reason = StopReason::Stop;
        if dropped > 0 {
            let mut transformations: Vec<_> = (0..dropped)
                .map(|i| json!({"type": "thinking_dropped", "path": format!("messages.{i}.content.0")}))
                .collect();
            transformations.push(json!({"type": "something_else"}));
            append_assistant_message_diagnostic(
                &mut a.diagnostics,
                AssistantMessageDiagnostic {
                    r#type: "anthropic_input_transformations".to_string(),
                    timestamp: 1,
                    error: None,
                    details: Some(json!({ "transformations": transformations })),
                },
            );
        }
        Message::Assistant(a)
    }

    fn counts(mgr: &SessionManager) -> (usize, usize) {
        thinking_drop_counts(&mgr.branch_path(None))
    }

    #[test]
    fn counts_only_thinking_dropped_in_the_right_diagnostic_type() {
        let Message::Assistant(mut a) = assistant(2) else {
            unreachable!()
        };
        assert_eq!(dropped_thinking_blocks(&a), 2);
        // Same payload under another diagnostic type, and a non-array `transformations`: ignored.
        a.diagnostics.as_mut().unwrap()[0].r#type = "retry".to_string();
        assert_eq!(dropped_thinking_blocks(&a), 0);
        a.diagnostics.as_mut().unwrap()[0].r#type = "anthropic_input_transformations".to_string();
        a.diagnostics.as_mut().unwrap()[0].details = Some(json!({"transformations": "x"}));
        assert_eq!(dropped_thinking_blocks(&a), 0);
    }

    /// The accessor reads the LAST TWO assistant entries of a real persisted session, after a
    /// reopen from disk — which also proves `diagnostics` survives the JSONL serde (the
    /// hand-written `AssistantMessage` serializer and its `Deserialize`).
    ///
    /// **Red if the last entry is taken as "previous"** (pi's pre-persistence reading): the pair
    /// comes out `(1, 1)` where `(0, 1)` is expected and the `(0 then 1)` assertion fails.
    #[test]
    fn last_two_assistants_of_a_reopened_jsonl_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut mgr = SessionManager::open(&path).unwrap();
        assert_eq!(counts(&mgr), (0, 0), "no assistant yet");

        mgr.append_message(assistant(0)).unwrap();
        assert_eq!(counts(&mgr), (0, 0));
        mgr.append_message(assistant(1)).unwrap();
        assert_eq!(
            counts(&mgr),
            (0, 1),
            "(0 then 1): previous is the one BEFORE the last"
        );
        mgr.append_message(assistant(1)).unwrap();
        assert_eq!(counts(&mgr), (1, 1), "(1 then 1): the count did not rise");
        mgr.append_message(assistant(2)).unwrap();
        assert_eq!(counts(&mgr), (1, 2));

        drop(mgr);
        let reopened = SessionManager::open(&path).unwrap();
        assert_eq!(
            counts(&reopened),
            (1, 2),
            "diagnostics round-trip through the JSONL file"
        );
    }
}
