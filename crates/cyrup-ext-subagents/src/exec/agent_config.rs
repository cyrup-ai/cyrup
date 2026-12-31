//! The static, execution-ready "what to run and how" input surface (arch-SA §3.4):
//! [`AgentConfig`], [`ResolvedAgentPersona`], [`resolve_step_agent_config`], [`RunOptions`], and
//! [`LiveEventSink`]. Split out of `exec/mod.rs`'s own "AgentConfig / RunOptions / SingleResult"
//! section; [`crate::exec::run_result::SingleResult`] is that section's output-contract half.

use std::path::PathBuf;
use std::time::Instant;

use cyrup_core::{CancelToken, ModelId, ProviderId};

use crate::discovery::types::{
    AgentDefinition, AgentReadScope, OutputMode, OutputSpec, SystemPromptMode, ToolRef,
};
use crate::exec::acceptance::AcceptanceContract;
use crate::exec::fallback::ModelOverride;
use crate::exec::output::OutputCap;
use crate::fork_context::{ContextMode, ForkContext};
use crate::spawn::depth::DepthEnvelope;

// ================================================================================================
// AgentConfig / RunOptions / SingleResult (arch-SA §3.4)
// ================================================================================================

/// The resolved, execution-ready subset of an [`AgentDefinition`] this module's foreground
/// executor needs (arch-SA §3.4). Deliberately narrower than the full `AgentDefinition` — this
/// type carries only what `run_sync` itself branches on, not discovery/management metadata
/// (`source`, `file_path`, `present_fields`, …) that has no bearing on one execution.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// The agent's local (unqualified) name — the identity the control loop stamps onto every
    /// raised [`crate::exec::control::ControlEvent`], and the `agent` input
    /// [`crate::exec::acceptance::AcceptanceContract::heuristic_default`] classifies.
    pub name: String,
    pub model: Option<ModelId>,
    /// SUBA-167 — [`Self::model`] is the `subagents.defaultModel` fill
    /// ([`crate::discovery::types::AgentModelSourceInfo::SettingsDefault`]), not a model the
    /// operator pinned on this agent. A Claude Code adapter never passes such a model as `--model`
    /// (pi `agentPinnedModel`, `claude-code-adapter.ts:91-100` @v0.76.1): it is a default for Pi
    /// children only.
    pub model_is_settings_default: bool,
    /// SUBA-088 — pi `AgentConfig.modelProvider` (`agents.ts:144` @v0.64.0), copied off
    /// [`AgentDefinition::model_provider`]: the provider this agent's BARE model ids resolve
    /// against, consumed by `run_sync`'s ladder as `agent.modelProvider ??
    /// options.preferredModelProvider` (`runs/foreground/execution.ts:1885`) — see
    /// [`RunOptions::preferred_provider`] for the second rung.
    pub model_provider: Option<ProviderId>,
    pub fallback_models: Vec<ModelId>,
    /// The agent's frontmatter reasoning level (func-SA §4.1 `AgentDefinition::thinking`) as pi's
    /// OPEN string, applied to the child's `--model` argument as a `:<value>` suffix at spawn time via
    /// [`crate::exec::apply_thinking_suffix`] (pi `applyThinkingSuffix`,
    /// `runs/shared/pi-args.ts:238-252` @v0.57.0) — `None` leaves the
    /// per-attempt model id untouched. Carrying the raw string (rather than a closed on-only enum)
    /// means an explicit `Some("off")` now reaches the child as `:off`, exactly like pi, instead of
    /// being conflated with `None` and dropped.
    pub thinking: Option<String>,
    pub system_prompt_mode: SystemPromptMode,
    pub system_prompt_body: String,
    pub tools: Option<Vec<ToolRef>>,
    /// SUBA-092 — the agent's `excludeTools` (pi `ResolvePiLaunchToolPlanInput.excludeTools`,
    /// `runs/shared/pi-args.ts:301` @v0.64.0), flattened from
    /// [`AgentDefinition::exclude_tools`]'s `Option` exactly as pi's `input.excludeTools ?? []`
    /// (`:502`) does. Subtracted from the child's declared builtin set and direct-MCP names at
    /// spawn time, or emitted as `--exclude-tools` when nothing pins an allowlist.
    pub exclude_tools: Vec<String>,
    /// SUBA-111 — pi `agent.allowedAgents`, passed to `buildInProcessChildLaunch` as
    /// `descendantAllowedAgents` (`execution.ts:403`, `runner-child-launch.ts:53` @v0.71.0) and
    /// turned there into an agent-sourced capability ceiling on the CHILD
    /// (`child-launch.ts:185-187`). `None` = no bound declared.
    pub allowed_agents: Option<Vec<String>>,
    /// SUBA-092 — pi `ResolvePiLaunchToolPlanInput.allowNestedSubagents` (`pi-args.ts:302`): the
    /// independent nested-delegation grant folded into `fanoutAuthorized` (`:505-509`). Only
    /// `Some(true)` counts (`input.allowNestedSubagents === true`).
    pub allow_nested_subagents: Option<bool>,
    /// Extension-allowlist tri-state (func-SA §4.1 `AgentDefinition::extensions`): `Some(list)`
    /// emits `--no-extensions` plus an explicit `--extension` for each entry (discovery off, exact
    /// allowlist); `None` leaves the child's own extension discovery on (pi `runs/shared/pi-args.ts:128-137`).
    pub extensions: Option<Vec<String>>,
    /// Child-only extension paths always threaded as `--extension`, visible to the spawned child
    /// even when not visible to the orchestrator (pi `subagentOnlyExtensions`).
    pub subagent_only_extensions: Vec<String>,
    pub output: Option<crate::discovery::types::OutputSpec>,
    /// pi's `PI_SUBAGENT_INHERIT_PROJECT_CONTEXT` env flag: whether the child inherits the parent's
    /// project-context files (`AGENTS.md`/`CLAUDE.md`) — threaded to the child as
    /// `CYRUP_SUBAGENT_INHERIT_PROJECT_CONTEXT=1|0` (pi `runs/shared/pi-args.ts:215` @v0.34.0).
    pub inherit_project_context: bool,
    /// SUBA-101 — the child inherits the parent's global context files (pi `inheritGlobalContext`).
    pub inherit_global_context: bool,
    /// SUBA-102 — extra tool names this child counts as mutating (pi `mutationTools`).
    pub mutation_tools: Option<Vec<String>>,
    /// SUBA-100 — the Herdr saved machine this child is placed on (pi `machine`).
    pub machine: Option<String>,
    /// SUBA-178 — the runner launcher this agent names (pi `AgentConfig.launcher`). Cleared by the
    /// background runner once it verified it runs under that launcher; a `Some` reaching
    /// [`crate::exec::run_sync`] means nobody wrapped this child, and it is refused there.
    pub launcher: Option<String>,
    /// Whether the child inherits skills discovery: when `false`, the child is spawned with
    /// `--no-skills` and `CYRUP_SUBAGENT_INHERIT_SKILLS=0` (pi `runs/shared/pi-args.ts:156,216` @v0.34.0).
    pub inherit_skills: bool,
    /// The agent's own frontmatter `skills` list (func-SA §4.1, R-SA-017). These are the
    /// EXPLICITLY-configured skill names resolved to `<available_skills>` pointers and injected into
    /// the child's system prompt at spawn (pi `execution.ts:935-952`, via
    /// [`crate::discovery::skills::resolve_skills_with_fallback`]/`build_skill_injection`). This is
    /// ORTHOGONAL to [`AgentConfig::inherit_skills`]: an agent that does not inherit the parent's
    /// own skill discovery (`--no-skills`) still receives its own explicitly-listed skills as lazy
    /// pointers, exactly like pi. Empty (the common case) short-circuits skill resolution entirely —
    /// no discovery pass runs.
    pub skills: Vec<String>,
    /// The byte/line truncation budget for this agent's delivered output (R-SA-042). Reuses
    /// [`crate::exec::output::OutputCap`] directly (the type `exec/output.rs` already defines and tests)
    /// rather than inventing a second, competing cap type — architecture.md §3.4's illustrative
    /// `AgentConfig::max_output: OutputCap` sketch predates that module's own landing; this field
    /// is the real wiring of that sketch onto the type that actually exists.
    pub max_output: OutputCap,
    /// Effective recursion-depth ceiling this agent declares for ITS OWN children, feeding
    /// [`crate::spawn::depth::next_envelope`]'s tightening-only merge (R-SA-056) — `None` means
    /// "no agent-level tightening; pass the inherited ceiling through unchanged".
    pub max_subagent_depth: Option<u32>,
    /// Depth envelope this process itself resolved at startup ([`crate::spawn::depth::resolve_effective_depth`]),
    /// threaded through so `run_sync` can compute the CHILD's envelope via `next_envelope` before
    /// ever building the spawn env overlay (R-SA-054/055/056).
    pub depth: DepthEnvelope,
    /// The agent's `memory:` scope (pi `AgentConfig.memory`). Resolved at spawn into the
    /// persistent-memory block folded onto the child's persona system prompt
    /// ([`crate::discovery::agent_memory::build_agent_memory_injection`], pi
    /// `execution.ts:1058-1061`).
    pub memory: Option<crate::discovery::types::AgentMemoryConfig>,
    /// The agent's validated `toolBudget:` (pi `AgentConfig.toolBudget`). Encoded into the child's
    /// [`crate::exec::tool_budget::TOOL_BUDGET_ENV`] at spawn; the child-side runtime
    /// ([`crate::prompt_runtime`]) is what actually nudges and blocks.
    pub tool_budget: Option<crate::discovery::types::ResolvedToolBudget>,
    /// SUBA-074 — the agent's declared execution runner, carried so the pre-ladder refusal in
    /// [`crate::exec::run_sync`] fires identically on every dispatch path. `None` and
    /// `Some(AgentRunnerConfig::Pi)` both mean the native child this crate spawns.
    pub runner: Option<crate::runner::AgentRunnerConfig>,
    /// SUBA-082 — the agent's declared acceptance role
    /// ([`AgentDefinition::acceptance_role`]), read by `run_sync`'s acceptance resolution
    /// (`resolve_run_acceptance`) exactly where pi reads `agent.acceptanceRole`
    /// (`runs/foreground/execution.ts:1834` @v0.64.0). `None` = no role declared, so the
    /// agent-name alternations decide.
    pub acceptance_role: Option<crate::exec::acceptance::model::AcceptanceRole>,
    /// SUBA-082 — the agent's validated `acceptance:` launch default
    /// ([`AgentDefinition::default_acceptance`]). Carried for the same reason `runner` is
    /// (so the projection is a faithful copy of the definition), but NOT consulted by
    /// `run_sync`: pi applies it only to a SINGLE-agent launch's params
    /// (`applySingleAgentLaunchDefaults`, `subagent-executor.ts:2690-2692` @v0.64.0), which this
    /// crate does in `extension/tool/routing.rs::route_single` before `RunOptions` exist.
    pub default_acceptance: Option<serde_json::Value>,
}

impl AgentConfig {
    /// Build an [`AgentConfig`] from a fully-resolved [`AgentDefinition`] plus the depth envelope
    /// this process itself resolved. A thin projection, not a re-derivation: every field here is
    /// copied straight off `agent`, never reclassified.
    #[must_use]
    pub fn from_agent_definition(agent: &AgentDefinition, depth: DepthEnvelope) -> Self {
        Self {
            inherit_global_context: agent.inherit_global_context,
            // SUBA-100 — the agent rung of `s.machine ?? params.machine ?? a.machine`.
            machine: agent.machine.clone(),
            launcher: agent.launcher.clone(),
            mutation_tools: agent.mutation_tools.clone(),
            name: agent.local_name.clone(),
            model: agent.model.clone(),
            model_is_settings_default: agent.model_source
                == Some(crate::discovery::types::AgentModelSourceInfo::SettingsDefault),
            model_provider: agent.model_provider.clone(),
            fallback_models: agent.fallback_models.clone(),
            thinking: agent.thinking.clone(),
            system_prompt_mode: agent.system_prompt_mode,
            system_prompt_body: agent.system_prompt_body.clone(),
            tools: agent.tools.clone(),
            exclude_tools: agent.exclude_tools.clone().unwrap_or_default(),
            allowed_agents: agent.allowed_agents.clone(),
            allow_nested_subagents: agent.allow_nested_subagents,
            extensions: agent.extensions.clone(),
            subagent_only_extensions: agent.subagent_only_extensions.clone().unwrap_or_default(),
            output: agent.output.clone(),
            inherit_project_context: agent.inherit_project_context,
            inherit_skills: agent.inherit_skills,
            skills: agent.skills.clone(),
            max_output: OutputCap::default(),
            max_subagent_depth: agent.max_subagent_depth,
            depth,
            memory: agent.memory.clone(),
            tool_budget: agent.tool_budget.clone(),
            runner: agent.runner.clone(),
            acceptance_role: agent.acceptance_role,
            default_acceptance: agent.default_acceptance.clone(),
        }
    }
}

/// A fully-resolved agent persona in **serializable** form (C13/T0.1) — the plan-time projection
/// of an [`AgentDefinition`] that the orchestrator resolves ONCE, at plan time, and carries
/// per-run into the hop-2 detached runner (via [`crate::background::runner_main::RunnerConfig`]'s
/// `resolved_agents` map) and into the foreground chain/parallel executor
/// ([`crate::background::runner_main::ExecSingleStepExecutor`]). It is the mechanism that lets a
/// chain/parallel/background step dispatch the **real named persona** (its own system prompt,
/// model, fallback ladder, tool allowlist, output spec, and completion-guard flag) instead of the
/// empty-system-prompt / `--model default` / guard-disabled placeholder the runner previously
/// synthesized because "the runner has no discovery access" — matching pi, where every child
/// resolves its agent config from the already-resolved `agents` list handed down to
/// `runSync(cwd, agents, agentName, …)` (`execution.ts:891-898`) /
/// `chain-execution.ts:1011` (`agents.find((a) => a.name === seqStep.agent)`), never
/// re-discovering (`parallel-execution.test.ts:134-172`).
///
/// This is a deliberately narrower, purely-serializable subset of [`AgentConfig`]: it carries no
/// [`OutputCap`] (`AgentConfig::from_agent_definition` always seeds that from `OutputCap::default`,
/// so it is a pure runtime value with no plan-time provenance to serialize) and no
/// [`DepthEnvelope`] (`depth` is a per-*process* runtime value the detached runner resolves from
/// its OWN inherited `CYRUP_SUBAGENT_DEPTH`/`_MAX_DEPTH` env via
/// [`crate::spawn::depth::resolve_effective_depth`], never a plan-time input the orchestrator could
/// meaningfully bake in). The execution-ready [`AgentConfig`] is reconstituted at dispatch time by
/// [`ResolvedAgentPersona::to_agent_config`], which stamps the runner's own live depth envelope
/// onto the persona.
///
/// **Its serde impls are hand-written over the derived ones** (`remote = "Self"` makes the derives
/// inherent functions): serialization is exactly the derive's, and deserialization applies ONE
/// legacy rule before it (SUBA-101: an absent `inheritGlobalContext` reads as
/// `inheritProjectContext`; the reasons are on the `Deserialize` impl).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", remote = "Self")]
pub struct ResolvedAgentPersona {
    /// The agent's local (unqualified) name — exactly [`AgentConfig::name`].
    pub name: String,
    pub model: Option<ModelId>,
    /// SUBA-167 — see [`AgentConfig::model_is_settings_default`]; carried so a background or
    /// chain step's Claude Code launch keeps a `subagents.defaultModel` fill out of `--model` as
    /// the single-run path does. `#[serde(default)]` keeps an older on-disk config deserializable,
    /// and the `false` default is omitted on write, so a persona that never had the fill
    /// serializes — and digests — exactly as before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_is_settings_default: bool,
    /// SUBA-088 — the persona's `modelProvider` (see [`AgentConfig::model_provider`]), carried
    /// across the runner-config hand-off so a background/chain step qualifies its bare ids the
    /// same way the single-run path does. `#[serde(default)]` keeps an older on-disk config
    /// deserializable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<ProviderId>,
    pub fallback_models: Vec<ModelId>,
    /// The agent's own frontmatter reasoning level (pi's OPEN string), carried on the resolved persona
    /// so a chain/parallel/background step applies the SAME `:<value>` `--model` suffix the single-run
    /// path does (T4 thinking-suffix), including an explicit `off`. `#[serde(default)]` keeps the
    /// runner-config hand-off backward compatible.
    #[serde(default)]
    pub thinking: Option<String>,
    /// CFG-067 — the persona's own `toolTimeoutMs:` (pi `AgentConfig.defaultToolTimeoutMs`,
    /// `agents.ts:158`), carried across the runner-config hand-off so a chain/parallel/background
    /// step applies the SAME second rung of `resolveToolTimeoutMs` the single-run path does.
    /// `#[serde(default)]` keeps an older on-disk config deserializable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_tool_timeout_ms: Option<u64>,
    pub system_prompt_mode: SystemPromptMode,
    pub system_prompt_body: String,
    pub tools: Option<Vec<ToolRef>>,
    /// SUBA-092 — the agent's own `excludeTools`, carried so a chain/parallel/background step
    /// subtracts the SAME tools the single-run path does (pi threads `agentConfig.excludeTools`
    /// into every launch, `runs/background/async-execution.ts:948,1011,1741` @v0.64.0).
    /// `#[serde(default)]` keeps the runner-config hand-off backward compatible.
    #[serde(default)]
    pub exclude_tools: Vec<String>,
    /// SUBA-111 — pi `agent.allowedAgents`, passed to `buildInProcessChildLaunch` as
    /// `descendantAllowedAgents` (`execution.ts:403`, `runner-child-launch.ts:53` @v0.71.0) and
    /// turned there into an agent-sourced capability ceiling on the CHILD
    /// (`child-launch.ts:185-187`). `None` = no bound declared.
    pub allowed_agents: Option<Vec<String>>,
    /// SUBA-092 — the agent's own `allowNestedSubagents` grant, carried for the same reason
    /// (`async-execution.ts:949,1012,1742`). `#[serde(default)]` keeps the hand-off compatible.
    #[serde(default)]
    pub allow_nested_subagents: Option<bool>,
    /// The agent's own extension allowlist tri-state, carried so a chain/parallel/background step
    /// threads `--no-extensions`/`--extension` identically to the single-run path (T4 inherit
    /// flags). `#[serde(default)]` keeps the runner-config hand-off backward compatible.
    #[serde(default)]
    pub extensions: Option<Vec<String>>,
    /// The agent's own child-only extension paths, carried so a chain/parallel/background step
    /// threads them as `--extension` identically to the single-run path. `#[serde(default)]` keeps
    /// the runner-config hand-off backward compatible.
    #[serde(default)]
    pub subagent_only_extensions: Vec<String>,
    pub output: Option<OutputSpec>,
    /// The agent's own project-context inheritance flag, carried so a chain/parallel/background
    /// step threads `CYRUP_SUBAGENT_INHERIT_PROJECT_CONTEXT` identically to the single-run path.
    /// `#[serde(default)]` keeps the runner-config hand-off backward compatible.
    #[serde(default)]
    pub inherit_project_context: bool,
    /// SUBA-101 — carried so every step threads global-context inheritance identically. A config
    /// written before this field existed reads it as `inheritProjectContext`, not `false` (see
    /// the `Deserialize` impl).
    #[serde(default)]
    pub inherit_global_context: bool,
    /// SUBA-102 — carried so every step's child counts the same extra tools as mutating.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutation_tools: Option<Vec<String>>,
    /// SUBA-100 — carried so every step is placed on the same Herdr machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
    /// SUBA-178 — the agent's runner launcher name (pi `launcher`), carried so the runner can
    /// check every step runs under the launcher it was started with, and so a revive's recorded
    /// launcher can overlay it ([`crate::background::recovery_descriptor::RecoveryDescriptor`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<String>,
    /// The agent's own skills inheritance flag, carried so a chain/parallel/background step threads
    /// `--no-skills`/`CYRUP_SUBAGENT_INHERIT_SKILLS` identically to the single-run path.
    /// `#[serde(default)]` keeps the runner-config hand-off backward compatible.
    #[serde(default)]
    pub inherit_skills: bool,
    /// The agent's own frontmatter `skills` list, carried so a chain/parallel/background step
    /// injects the SAME `<available_skills>` pointer block the single-run path does — resolved and
    /// injected at the shared `run_sync` chokepoint via [`AgentConfig::skills`] (pi resolves each
    /// child's skills from the already-resolved agent config, `async-execution.ts:429,876` @v0.34.0).
    /// `#[serde(default)]` keeps the runner-config hand-off backward compatible.
    #[serde(default)]
    pub skills: Vec<String>,
    /// The agent's own recursion-depth ceiling for ITS children (R-SA-056's tightening-only merge
    /// input), preserved so [`crate::spawn::depth::next_envelope`] can apply it at the child spawn
    /// boundary.
    pub max_subagent_depth: Option<u32>,
    /// The agent's own persona-level `defaultContext` (func-SA §4.1 `AgentDefinition::default_context`).
    /// Carried on the resolved persona so the orchestrator can, when a call site OMITS `context`,
    /// fall back to each requested agent's OWN default via
    /// [`crate::fork_context::resolve_effective_context`] (pi `resolveAgentDefaultContextPolicy`,
    /// `subagent-executor.ts:1875-1891`) — matching pi, where the already-resolved `agents` list the
    /// executor consults carries `defaultContext`. `#[serde(default)]` keeps the one-shot
    /// runner-config hand-off backward compatible.
    #[serde(default)]
    pub default_context: Option<ContextMode>,
    /// The agent's own `memory:` scope, carried so a chain/parallel/background step folds the SAME
    /// persistent-memory block onto the child persona the single-run path does.
    /// `#[serde(default)]` keeps the runner-config hand-off backward compatible.
    #[serde(default)]
    pub memory: Option<crate::discovery::types::AgentMemoryConfig>,
    /// The agent's own validated `toolBudget:`, carried so a chain/parallel/background step hands
    /// the child the SAME budget the single-run path does. `#[serde(default)]` keeps the
    /// runner-config hand-off backward compatible.
    #[serde(default)]
    pub tool_budget: Option<crate::discovery::types::ResolvedToolBudget>,
    /// SUBA-074 — the agent's declared execution runner, carried across the hop-2 process
    /// boundary so a chain/parallel/background step refuses an unsupported runner exactly as the
    /// single-run path does. `#[serde(default)]` keeps an older on-disk config deserializable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<crate::runner::AgentRunnerConfig>,
    /// SUBA-082 — the agent's declared acceptance role, carried across the hop-2 process
    /// boundary so a chain/parallel/background step infers its acceptance level from the SAME
    /// role the single-run path does (pi threads `acceptanceRole: a.acceptanceRole` into every
    /// background launch, `runs/background/async-execution.ts:978,1036,1044,1122,1130,1768,1799`
    /// @v0.64.0). `#[serde(default)]` keeps an older on-disk config deserializable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acceptance_role: Option<crate::exec::acceptance::model::AcceptanceRole>,
    /// SUBA-082 — the agent's validated `acceptance:` launch default, carried so the persona is a
    /// faithful copy of the definition (see [`AgentConfig::default_acceptance`] for why no
    /// chain/parallel/background step ever APPLIES it). `#[serde(default)]` keeps an older
    /// on-disk config deserializable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_acceptance: Option<serde_json::Value>,
    /// The definition file this persona was projected from ([`AgentDefinition::file_path`]),
    /// carried so the async recovery descriptor can record pi's `agentFilePath`
    /// (`recoveryAgentConfig.filePath`, `runs/background/async-execution.ts:2028` @v0.68.0). Read
    /// back only when a revive finds the agent gone from discovery and synthesises the persona
    /// from the descriptor instead (`subagent-executor.ts:1903`). `#[serde(default)]` keeps an
    /// older on-disk config deserializable; `skip_serializing_if` keeps a persona that never
    /// knew its file byte-identical on the hand-off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<PathBuf>,
}

impl serde::Serialize for ResolvedAgentPersona {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // The derived (inherent, `remote = "Self"`) serializer, unchanged.
        Self::serialize(self, serializer)
    }
}

/// The derived deserializer, after SUBA-101's legacy rule: a persona serialized before
/// `inheritGlobalContext` existed (no such key) reads it as its own `inheritProjectContext`, never
/// `false`.
///
/// It is upstream's rule for the same situation on the recovery descriptor
/// (`async-resume.ts:368` @v0.68.0: `if (parsed.inheritGlobalContext === undefined)
/// parsed.inheritGlobalContext = parsed.inheritProjectContext;`, ported as
/// `RecoveryDescriptor::effective_inherit_global_context`), and it is also exactly what the
/// pre-field cyrup child did: with the project flag on it kept the whole `<project_context>`
/// section — the global `AGENTS.md` included — and with it off it stripped the whole section. A
/// plain `#[serde(default)]` (`false`) would instead strip the global context from every legacy
/// persona whose project flag was ON, which that child never did.
impl<'de> serde::Deserialize<'de> for ResolvedAgentPersona {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = serde_json::Value::deserialize(deserializer)?;
        if let Some(object) = value.as_object_mut()
            && !object.contains_key("inheritGlobalContext")
        {
            let project = object
                .get("inheritProjectContext")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            object.insert(
                "inheritGlobalContext".to_string(),
                serde_json::Value::Bool(project),
            );
        }
        // The derived (inherent) deserializer over the amended object.
        Self::deserialize(value).map_err(serde::de::Error::custom)
    }
}

impl ResolvedAgentPersona {
    /// Project a fully-resolved [`AgentDefinition`] into its serializable persona — a thin copy,
    /// never a re-derivation, of exactly the fields [`AgentConfig::from_agent_definition`] itself
    /// copies (minus the two pure-runtime values `max_output`/`depth` this type deliberately omits;
    /// see the type-level doc).
    #[must_use]
    pub fn from_agent_definition(agent: &AgentDefinition) -> Self {
        Self {
            inherit_global_context: agent.inherit_global_context,
            machine: agent.machine.clone(),
            launcher: agent.launcher.clone(),
            mutation_tools: agent.mutation_tools.clone(),
            name: agent.local_name.clone(),
            model: agent.model.clone(),
            model_is_settings_default: agent.model_source
                == Some(crate::discovery::types::AgentModelSourceInfo::SettingsDefault),
            model_provider: agent.model_provider.clone(),
            fallback_models: agent.fallback_models.clone(),
            thinking: agent.thinking.clone(),
            // CFG-067 — copied, never re-derived, exactly as every other field here is.
            default_tool_timeout_ms: agent.default_tool_timeout_ms,
            system_prompt_mode: agent.system_prompt_mode,
            system_prompt_body: agent.system_prompt_body.clone(),
            tools: agent.tools.clone(),
            exclude_tools: agent.exclude_tools.clone().unwrap_or_default(),
            allowed_agents: agent.allowed_agents.clone(),
            allow_nested_subagents: agent.allow_nested_subagents,
            extensions: agent.extensions.clone(),
            subagent_only_extensions: agent.subagent_only_extensions.clone().unwrap_or_default(),
            output: agent.output.clone(),
            inherit_project_context: agent.inherit_project_context,
            inherit_skills: agent.inherit_skills,
            skills: agent.skills.clone(),
            max_subagent_depth: agent.max_subagent_depth,
            default_context: agent.default_context,
            memory: agent.memory.clone(),
            tool_budget: agent.tool_budget.clone(),
            runner: agent.runner.clone(),
            acceptance_role: agent.acceptance_role,
            default_acceptance: agent.default_acceptance.clone(),
            file_path: Some(agent.file_path.clone()),
        }
    }

    /// Reconstitute the execution-ready [`AgentConfig`] from this persona, stamping the dispatching
    /// process's own live [`DepthEnvelope`] onto it (the depth is a per-process runtime value, not a
    /// plan-time one — see this type's doc). `max_output` is seeded from `OutputCap::default`,
    /// identically to [`AgentConfig::from_agent_definition`].
    #[must_use]
    pub fn to_agent_config(&self, depth: DepthEnvelope) -> AgentConfig {
        AgentConfig {
            inherit_global_context: self.inherit_global_context,
            machine: self.machine.clone(),
            launcher: self.launcher.clone(),
            mutation_tools: self.mutation_tools.clone(),
            name: self.name.clone(),
            model: self.model.clone(),
            model_is_settings_default: self.model_is_settings_default,
            model_provider: self.model_provider.clone(),
            fallback_models: self.fallback_models.clone(),
            thinking: self.thinking.clone(),
            system_prompt_mode: self.system_prompt_mode,
            system_prompt_body: self.system_prompt_body.clone(),
            tools: self.tools.clone(),
            exclude_tools: self.exclude_tools.clone(),
            allowed_agents: self.allowed_agents.clone(),
            allow_nested_subagents: self.allow_nested_subagents,
            extensions: self.extensions.clone(),
            subagent_only_extensions: self.subagent_only_extensions.clone(),
            output: self.output.clone(),
            inherit_project_context: self.inherit_project_context,
            inherit_skills: self.inherit_skills,
            skills: self.skills.clone(),
            max_output: OutputCap::default(),
            max_subagent_depth: self.max_subagent_depth,
            depth,
            memory: self.memory.clone(),
            tool_budget: self.tool_budget.clone(),
            runner: self.runner.clone(),
            acceptance_role: self.acceptance_role,
            default_acceptance: self.default_acceptance.clone(),
        }
    }
}

/// Resolve one already-discovered [`AgentDefinition`] to its serializable [`ResolvedAgentPersona`]
/// at **plan time** (T0.1). This is the canonical resolver the orchestrator (`extension.rs`) calls
/// for every distinct agent named by a chain/parallel/background step's [`crate::spawn::chain_graph::SingleStepSpec::agent`],
/// stashing the results in [`crate::background::runner_main::RunnerConfig::resolved_agents`] (for a
/// background run) or handing them straight to
/// [`crate::background::runner_main::ExecSingleStepExecutor::foreground`] (for a foreground
/// `/chain`//`/parallel` run) — so the runner dispatches the REAL persona and NEVER re-discovers
/// (`RunnerConfig`'s own "never re-discovers agents" contract). The discovery lookup itself
/// (name -> `AgentDefinition`) stays the orchestrator's job (it owns the discovery pipeline,
/// `extension.rs::resolve_agent`); this function is the pure definition -> persona projection that
/// keeps that resolution identical to the single-run path's [`AgentConfig::from_agent_definition`].
#[must_use]
pub fn resolve_step_agent_config(agent: &AgentDefinition) -> ResolvedAgentPersona {
    ResolvedAgentPersona::from_agent_definition(agent)
}

/// R-SA-041: distinguishes "the caller didn't specify a model override" from "explicitly use this
/// model" — re-exported here under `exec`'s own namespace so `RunOptions::model_override` has a
/// stable, documented home even though the type itself is [`crate::exec::fallback`]'s (one canonical owner,
/// consumed by this module rather than redefined).
pub use crate::exec::fallback::ModelOverride as RunModelOverride;

/// Every per-call parameter [`crate::exec::run_sync`] needs beyond the resolved [`AgentConfig`] and task text
/// (arch-SA §3.4). Threaded through unmodified across every model-fallback attempt for this one
/// task (R-SA-035's deadline-monotonicity requirement, restated at the type level: nothing in
/// this struct is ever recomputed mid-ladder).
#[derive(Debug, Clone)]
pub struct RunOptions {
    pub cwd: PathBuf,
    /// Monotonically shrinking deadline, computed ONCE at the start of the outer (chain/parallel/
    /// single) call and passed through unmodified to every subsequent attempt (R-SA-035).
    /// `None` means no wall-clock timeout at all.
    pub deadline_at: Option<Instant>,
    /// The NOMINAL foreground timeout budget in milliseconds (pi `timeoutMs`/`maxRuntimeMs`, aliases
    /// resolved by the orchestrator, `subagent-executor.ts:1951-1968`). Distinct from `deadline_at`
    /// (the actual wall-clock instant the timer fires at): `timeout_ms` is what the timed-out
    /// message renders (`Subagent timed out after {ms}ms.`, pi `formatTimeoutMessage`), while
    /// `deadline_at` is what [`crate::exec::run_sync`] actually races the child against. Normally the orchestrator
    /// sets `deadline_at = now + timeout_ms` once; when only `timeout_ms` is set, `run_sync` derives
    /// the deadline from it (pi `resolveAttemptTimeout`: `deadlineAt ?? now + timeoutMs`). `None`
    /// means no foreground timeout at all.
    pub timeout_ms: Option<u64>,
    /// CFG-067 — pi `options.toolTimeoutMs` (`shared/types.ts:2460`), already through
    /// `resolveToolTimeoutMs`'s four rungs (call > agent frontmatter > `config.toolTimeoutMs` >
    /// `CYRUP_SUBAGENT_TOOL_TIMEOUT_MS`). It is the CONFIGURED value, not the effective one: the
    /// per-tool-name fast defaults and the exemption list are applied per call by
    /// [`crate::exec::tool_timeout::effective_tool_timeout_ms`] at the moment a tool starts, which
    /// is why `None` here does NOT mean "no tool ever has a deadline".
    pub tool_timeout_ms: Option<u64>,
    pub output_path: Option<PathBuf>,
    pub output_mode: OutputMode,
    /// Where this run's structured-output capture directory lives, and therefore whether it
    /// OUTLIVES the run — pi's per-path `baseDir` argument to `createStructuredOutputRuntime`.
    ///
    /// `None` is pi's FOREGROUND policy (`subagent-executor.ts:3780-3787`): the capture goes under
    /// [`crate::background::attempt_scratch_dir`] and
    /// [`crate::exec::structured::StructuredOutputCleanupGuard`] removes it when the run ends, so
    /// nothing is left behind and [`crate::exec::SingleResult::structured_output_path`] is `None`
    /// — the value travels inline in [`crate::exec::SingleResult::structured_output`] instead.
    ///
    /// `Some(dir)` is pi's ASYNC policy (`subagent-runner.ts:783-785`): the capture goes in a
    /// RUN-SCOPED directory beside the run's output file and is deliberately NOT swept — upstream
    /// never calls `cleanupStructuredOutputRuntime` on that path — so the path stays resolvable
    /// for a consumer reading the terminal `ResultFile` long after the run ended. This is what
    /// makes `WaitCompletionChild.structuredOutputPath` (`shared/types.ts:1345`) worth publishing:
    /// it is the escape hatch for a document over the 4 KiB inline limit
    /// `wait-completions.ts:47-52` enforces.
    pub structured_output_dir: Option<PathBuf>,
    /// SUBA-054 — the run's declared read paths, pi's `reads` binding at
    /// `runs/foreground/subagent-executor.ts:3869`:
    /// `readsOverride !== undefined ? readsOverride : agentConfig.defaultReads ?? false`.
    ///
    /// Carried UNRESOLVED (declared, not existence-filtered): resolution needs [`Self::cwd`], which
    /// is upstream's `effectiveCwd`, and it happens once in [`crate::exec::build_task_text`] through
    /// `spawn::chain_graph::build_single_reads_instruction`. `None` is upstream's `false` — no read
    /// instruction at all.
    ///
    /// Before this existed, `defaultReads` was parsed off frontmatter and rendered in agent
    /// listings but never reached a run: the bundled `reviewer`'s `defaultReads: plan.md,
    /// progress.md` was documentation. Chain steps had the instruction all along, through the
    /// separate `SingleStepSpec::reads` → `build_chain_instructions` path.
    pub reads: Option<Vec<PathBuf>>,
    pub structured_output_schema: Option<serde_json::Value>,
    /// R-SA-041's inherit sentinel — `Inherit` MUST NOT itself fall through to a global
    /// cross-session default inside [`crate::exec::run_sync`]; a caller wanting that global-default behavior
    /// resolves it explicitly before constructing this struct.
    pub model_override: ModelOverride,
    /// SUBA-167 — the caller's or step's `model` AS TYPED: before session-model inheritance and
    /// with any `:level` suffix intact. Read only by a Claude Code launch, whose `--model`/
    /// `--effort` come from it (pi `resolveClaudeCodeOverride({ model: s.model, … })`,
    /// `async-execution.ts:1103` @v0.76.1). [`Self::model_override`] cannot serve: it is the
    /// POST-inheritance value, so a parent session's model would become the CLI's `--model`.
    /// `None` when the launch named no model.
    pub launch_model: Option<ModelId>,
    /// SUBA-088 — pi `preferredModelProvider: currentProvider` (`subagent-executor.ts:3825`
    /// @v0.64.0, `currentProvider = parentModel?.provider` at `:3648`; the async runner's
    /// `ctx.currentModelProvider`, `:1297`): the PARENT session's provider, the second rung of
    /// `agent.modelProvider ?? options.preferredModelProvider` (`execution.ts:1885`) under which
    /// `run_sync` qualifies a BARE candidate id before spawn
    /// ([`crate::exec::fallback::build_model_candidates`]). Derived from the remembered parent
    /// model with [`crate::exec::fallback::provider_of`]; `None` (headless / no live session)
    /// leaves a bare id for the child to resolve, exactly as before this field was consumed.
    pub preferred_provider: Option<ProviderId>,
    /// SUBA-155 — the PARENT session's model as `provider/id` (pi `parentModel`, the third
    /// argument of `resolveModelScopesForAgent`, `src/runs/shared/model-scope.ts:160` @v0.74.0).
    ///
    /// The reserved `modelScope` allow tokens expand against it: `inherit` becomes this exact
    /// `provider/id`, and `scoped` degrades to it when the parent has no scoped-model snapshot.
    /// Carried beside [`Self::preferred_provider`] and derived from the SAME
    /// `inherited_session_model` that field is split off, so the two can never disagree about
    /// which session is the parent. `None` (headless / no live session) leaves a reserved token
    /// UNEXPANDED, which is upstream's fail-closed rule: an enforced scope made of reserved
    /// tokens then matches nothing and refuses the run rather than admitting everything.
    pub parent_model: Option<ModelId>,
    pub available_models: Vec<ModelId>,
    /// Hard-abort cancellation, raced independently of `interrupt` (arch-SA §5.1).
    pub cancel: CancelToken,
    /// Soft, per-run interrupt — distinct downstream consequences from `cancel`/timeout
    /// (R-SA-084 vs. R-SA-036); this module treats an interrupt firing identically to a timeout
    /// for ladder-termination purposes (both stop the fallback ladder outright) but records it
    /// under its own `interrupted` flag on [`crate::exec::SingleResult`] rather than conflating it with
    /// `timed_out`.
    pub interrupt: CancelToken,
    /// pi `options.share` (`execution.ts:1027`, the tool's SINGLE-mode `share` param). Its ONE
    /// effect at this port's baseline is pi's `sessionEnabled` term (`execution.ts:1412`): a
    /// `Some(true)` keeps the child's session store ON even without an explicit
    /// [`Self::session_dir`], so `--no-session` is not emitted (see
    /// [`crate::exec::build_attempt_spawn_plan`]). pi v0.34.0 has no gist upload of its own — the tool schema's
    /// legacy "Upload session to GitHub Gist" wording describes a capability neither side ships.
    pub share: Option<bool>,
    /// pi `options.sessionDir` (`runs/shared/pi-args.ts:107-111`): the directory the child persists its session
    /// under, passed through as `--session-dir <dir>` and created up front. Ignored when
    /// [`ForkContext::session_file_path`] resolved a concrete session FILE (pi's `sessionFile` wins
    /// that branch outright).
    pub session_dir: Option<PathBuf>,
    /// Per-call skill-name override (pi `options.skills`, `execution.ts:935`): when `Some`, these
    /// names are resolved and injected into the child prompt INSTEAD of the agent's own
    /// [`AgentConfig::skills`] (a chain/parallel step's `skills:` binding or the tool's `skill`
    /// param). `None` (the default) falls through to the agent's own list.
    pub skills: Option<Vec<String>>,
    /// The orchestrator's own cwd, used as the FALLBACK cwd for skill resolution when a skill named
    /// by the agent/step is absent from the execution [`RunOptions::cwd`] (pi `runtimeCwd`, the
    /// second arg to `resolveSkillsWithFallback`, `execution.ts:937`). `None` resolves skills
    /// against `cwd` alone (no fallback).
    pub runtime_cwd: Option<PathBuf>,
    /// pi `params.includeProgress` (`extension/schemas.ts:272` @v0.34.0, *"Include full progress in
    /// result (default: false)"*) — R-SA-043 compaction's ONE documented opt-out.
    ///
    /// `Some(true)` — and ONLY `Some(true)`, matching pi's truthiness gate `progress:
    /// params.includeProgress ? allProgress : undefined` (`subagent-executor.ts:3008` for SINGLE,
    /// `:2679` for PARALLEL) — makes [`crate::exec::run_sync`] assemble this run's own
    /// [`crate::tui::events::LiveProgressSnapshot`] onto [`crate::exec::SingleResult::progress`]. `None` and
    /// `Some(false)` leave that field `None`, which `skip_serializing_if` then omits from the wire
    /// entirely: the returned/persisted result is byte-for-byte what it was before the field
    /// existed.
    ///
    /// It never affects any OTHER field of [`crate::exec::SingleResult`] — the messages/transcript compaction
    /// R-SA-043 mandates is unconditional on both sides.
    pub include_progress: Option<bool>,
    pub agent_scope: Option<AgentReadScope>,
    /// The effective `subagents.modelScope` policy for this run (SUBA-003), threaded down from the
    /// orchestrator's own discovery pass — pi's `options.modelScope` (`execution.ts:1069`).
    ///
    /// Used here ONLY for the fallback ladder's warn-severity check on non-primary candidates; the
    /// hard, fail-closed refusal of an EXPLICIT out-of-scope model has already happened upstream in
    /// [`crate::exec::fallback::resolve_model_inheritance`], so by the time a `RunOptions` exists
    /// its `model_override` is known to be in scope (or the scope is not armed). `None` = no
    /// policy configured.
    pub model_scope: Option<crate::exec::model_scope::ModelScopeConfig>,
    /// SUBA-119 — pi's `options.modelOverrideFromParent` (`execution.ts:1836`): this run's model was
    /// INHERITED from the parent session rather than chosen for it, so model verification is OFF (the
    /// parent's own model is not a candidate this run selected, and the child reporting it is not a
    /// mismatch to report). Derived once at the launch site by
    /// [`crate::exec::fallback::model_override_is_from_parent`], beside the
    /// `resolve_model_inheritance` call that makes the decision.
    pub model_override_from_parent: bool,
    /// SUBA-119 — pi's `options.modelResponseAliases` (`model-resolution.ts:18`): operator-declared
    /// mappings from a launch candidate's BASE id to the raw response ids that legitimately identify
    /// it. `None` and an empty map behave identically; a declared entry makes
    /// [`crate::exec::model_verification::format_subagent_model_verification_error`] accept the
    /// observed id instead of failing the run.
    pub model_response_aliases: Option<std::collections::BTreeMap<String, Vec<String>>>,
    /// SUBA-078 — the effective `subagents.maxThinking` ceiling for this run (pi's
    /// `options.thinkingCeiling`, `runs/foreground/execution.ts:382`), already intersected with
    /// whatever this process itself inherited. `None` = no ceiling, so the bound is off.
    ///
    /// A REFUSAL bound, not a clamp: see [`crate::error::SubagentError::ThinkingCeilingViolation`].
    pub thinking_ceiling: Option<String>,
    /// Explicit acceptance-contract override for this task (func-SA §4.2 `acceptance`); `None`
    /// defers to [`AcceptanceContract::heuristic_default`] (R-SA-023).
    pub acceptance: Option<AcceptanceContract>,
    /// Resolved fork-context for this task, if any — normally produced by [`crate::exec::plan_batch`] ahead of
    /// time (R-SA-137) and threaded straight through here; `Fresh` (the default) when this task
    /// runs with no inherited session state.
    pub fork_context: ForkContext,
    /// A live raw-NDJSON-line sink the background hop-2 runner installs to observe this child's
    /// stdout as it streams (pi's `updateStepFromChildEvent` child-event pump,
    /// `subagent-runner.ts:2706-2861`), so it can fold `currentTool`/`recentTools`/token telemetry
    /// into `status.json` on the fly. `None` (the default) for the foreground single-run path and
    /// for tests, which have no live status file to update.
    pub live_events: Option<LiveEventSink>,
    /// The canonical parent-session anchor to inject into this child's spawn env overlay as
    /// [`crate::exec::PARENT_SESSION_ENV_VAR`] (proposed R-SA-P1, port doc §4 P-4). `Some(id)` is the EXPLICIT
    /// value — the launching session's own id from P-2 [`cyrup_ext::host::HostServices::session_id`]
    /// (captured at the root orchestrator's `SessionStart`). `None` (the default, and the detached
    /// hop-2 runner) defers to the INHERITED value already in this process's own
    /// `CYRUP_SUBAGENT_PARENT_SESSION` env; absent both, the anchor is omitted (empty). The
    /// permission companion reads it (`forwarding/mod.rs`) to address the parent's ask-forwarding
    /// inbox; this crate only ever WRITES it.
    pub parent_session_id: Option<String>,
    /// SUBA-158 — the LAUNCHING session's project trust, handed to this child (pi
    /// `ChildSessionLaunch.projectTrusted`, `src/runs/shared/child-session.ts:59` @v0.74.0, filled
    /// at every launch site from `sessionProjectTrust(ctx)`,
    /// `src/runs/foreground/subagent-executor.ts:645`).
    ///
    /// `Some(true)`/`Some(false)` reach the child as `--approve`/`--no-approve` and as
    /// [`crate::exec::PARENT_PROJECT_TRUSTED_ENV`] for the next hop. `None` is pi's `undefined` —
    /// "this host has no trust concept" — and emits neither, so the child decides for itself
    /// exactly as it did before this field existed. It is therefore the correct value for the
    /// detached hop-2 runner (which resolves the INHERITED env rung instead) and for every test.
    ///
    /// Filled at the foreground launch sites from
    /// [`cyrup_ext::host::HostServices::is_project_trusted`] — the direct analog of upstream's
    /// `ctx.isProjectTrusted()` — and `None` whenever the P-1 host slot is unbound, which is the
    /// one place cyrup can tell "no host" from "host says untrusted".
    pub parent_project_trusted: Option<bool>,
    /// Optional clarify/ask dispatch context (R-SA-037/119/120). When `Some`, [`crate::exec::drive_attempt::drive_attempt`]'s
    /// NDJSON loop fires [`crate::tui::intercom::spawn_clarify`] against the executor's single-slot
    /// [`crate::tui::intercom::AskLock`] the moment the child emits a BLOCKING `contact_supervisor`
    /// ask (`need_decision`/`interview`), surfacing the ask to the parent's human via the real
    /// `ClarifyChannel` and marking the attempt `detached` (bypassing acceptance). `None` (the
    /// default — the detached hop-2 runner, and tests with no channel) degrades to the prior
    /// no-clarify behavior. The intercom answer routes back to the still-alive child over the BROKER
    /// (a transport independent of this child's stdout), so the drive loop neither kills nor
    /// synchronously blocks on the child while the ask is outstanding.
    pub clarify: Option<crate::tui::intercom::ClarifyDispatch>,
    /// The launching orchestrator's own intercom presence target (pi
    /// `data.intercomBridge.orchestratorTarget`, `subagent-executor.ts:1765`), threaded into this
    /// child's spawn env overlay as [`crate::spawn::intercom_target::ENV_ORCHESTRATOR_TARGET`] so the
    /// spawned child's `IntercomExtension` reads non-`None` child-orchestrator metadata → registers
    /// `contact_supervisor` (addressed at THIS supervisor) + a broker presence under its own
    /// deterministic label (the child-bridge activation, pi `runs/shared/pi-args.ts:204-205`). `None` (headless /
    /// no live intercom session, and every no-intercom test) leaves the six child-bridge vars unset,
    /// so the spawned child registers no supervisor bridge — the clean no-intercom path. Gated
    /// together with [`Self::run_id`]: BOTH must be `Some` for the metadata to activate at all, so a
    /// half-set bridge env is never written.
    pub orchestrator_intercom_target: Option<String>,
    /// This run's id (pi `runId`), threaded into the child's spawn env as
    /// [`crate::spawn::nested_events::RUN_ID_ENV`] and folded into the child's own deterministic
    /// presence label via [`crate::spawn::intercom_target::resolve_subagent_intercom_target`]. Paired
    /// with [`Self::orchestrator_intercom_target`] — both `Some` is the child-bridge activation gate.
    pub run_id: Option<crate::background::RunId>,
    /// This child's flat index within its run (pi `childIndex`/`ctx.flatIndex`, `runs/shared/pi-args.ts:738-740`)
    /// — the `+1`-suffixed step position in its own presence label + the child's
    /// [`crate::spawn::nested_events::CHILD_INDEX_ENV`]. `None` defaults to `0` (a single top-level
    /// run has one child at index 0).
    pub child_index: Option<usize>,
    /// G90 — this child's OWN steer inbox directory
    /// (`<run_dir>/control/steer-targets/<flatIndex>/`), handed to the child process as
    /// [`crate::prompt_runtime::STEER_INBOX_ENV`].
    ///
    /// pi `steerInboxDir` (`runs/shared/pi-args.ts:67,251-252` @v0.34.0), supplied by the background runner as
    /// `stepSteerInboxDir(asyncDir, fi)` (`subagent-runner.ts:2313,2600,2797` @v0.34.0). This is the ONLY
    /// channel a steer request has to a running child: the parent drops a request into the
    /// run-level queue, the runner routes it into this per-child directory, and the child's own
    /// [`crate::prompt_runtime::SteeringInbox`] watches THIS path and injects each message into
    /// its live model turn. Without the env var the child never learns the path exists, and the
    /// whole verb is a write-only file drop — which is exactly what it was.
    ///
    /// `Some` on every path that has a control root to hang the directory off: a background/async
    /// child (the async run dir) and — since WORKFLOW_14 — a foreground WORKFLOW child, whose
    /// control root is the WORKFLOW's own run directory (WORKFLOW_13), carried to
    /// `build_foreground_run_options` on
    /// [`crate::extension::ForegroundChildSteerHandle`].
    ///
    /// `None` only for a plain (non-workflow) foreground SINGLE run, which has no run directory of
    /// any kind and no reachable steer route either — `action: "steer"` refuses it outright
    /// (`STEER_FOREGROUND_RUN_REFUSAL`) and `runs.steer` cannot address it, so a control tree built
    /// for one would be written by nobody. Upstream's `if (input.steerInboxDir)` guard survives for
    /// exactly that case and for embedders that supply no control tree at all.
    pub steer_inbox_dir: Option<PathBuf>,
    /// SUBA-049 — this child's OWN steer-acknowledgment directory
    /// (`<run_dir>/control/steer-acks/<flatIndex>/`), handed over as
    /// [`crate::prompt_runtime::STEER_ACK_DIR_ENV`].
    ///
    /// pi `steerAckDir` (`runs/shared/pi-args.ts:766-768` @v0.43.0, `if (input.steerAckDir)
    /// env[SUBAGENT_STEER_ACK_DIR_ENV] = input.steerAckDir`), read child-side at
    /// `subagent-prompt-runtime.ts:335`.
    ///
    /// This is the RETURN path, and without it the whole steer channel is one-way: the parent could
    /// write a request and could not learn whether it was taken, queued behind a full follow-up
    /// queue, or refused outright by a child whose host cannot inject messages at all. All three
    /// looked like success.
    pub steer_ack_dir: Option<PathBuf>,
    /// SUBA-049 — where this child publishes its steering capability
    /// (`<run_dir>/control/steer-capabilities/<flatIndex>.json`), handed over as
    /// [`crate::prompt_runtime::STEER_CAPABILITY_ENV`].
    ///
    /// pi `steerCapabilityPath` (`runs/shared/pi-args.ts:764-765` @v0.43.0), read child-side at
    /// `subagent-prompt-runtime.ts:334` and written from its `publishCapability` closure (`:360-362`).
    ///
    /// Separate from the ack directory because it answers a different question at a different time:
    /// the ack says what happened to ONE request, the capability says — before any request exists —
    /// whether this child can be steered at all and under which pid. A parent that sees
    /// `supported: false` knows not to wait out the acknowledgment timeout.
    pub steer_capability_path: Option<PathBuf>,
    /// SUBA-141 — where an external-CLI child writes its two bounded stream logs
    /// (`external-<flatIndex>.stdout.log` / `.stderr.log`): pi's `asyncDir: path.dirname(ctx.outputFile)`
    /// (`subagent-runner.ts:924` @v0.71.0) — the async run's own directory, which is what lets
    /// Fleet tail them inside its `[asyncDir]` containment (`fleet-view.ts:590-599`). Set by the
    /// background runner; `None` (a run with no run directory) falls back to the per-cwd attempt
    /// scratch directory.
    pub external_log_dir: Option<PathBuf>,
    /// pi `options.controlConfig` (`execution.ts:245`, threaded from `runSinglePath`'s
    /// `resolveControlConfig(deps.config.control, effectiveParams.control)`, `subagent-executor.ts:3385`
    /// @v0.34.0; the detached async runner reads the same value back out of its one-shot config,
    /// `subagent-runner.ts:1802`):
    /// the fully-resolved live-control thresholds/channels this run's attention pipeline runs
    /// against. `None` is pi's `?? DEFAULT_CONTROL_CONFIG` — control tracking ON with the stock
    /// 60s/240s/3 thresholds, NOT "off". Set
    /// [`crate::exec::control::ResolvedControlConfig::enabled`] to `false` to turn it off.
    pub control_config: Option<crate::exec::control::ResolvedControlConfig>,
    /// G80 — pi `options.artifactsDir` (`runs/foreground/execution.ts:1704`, threaded into
    /// `evaluateAcceptance` alongside [`Self::run_id`] and from there into
    /// `runMemoizedVerifyCommand`, `runs/shared/acceptance.ts:1072-1132` @v0.43.0): the run's
    /// artifacts root, under which a verify command's memoized result is recorded at
    /// `<artifacts_dir>/acceptance/verify/<run_id>/<cacheKey>.json`.
    ///
    /// BOTH this and [`Self::run_id`] must be `Some` for memoization to arm at all
    /// (`acceptance.ts:1085`); `None` — every caller with no artifacts root, and pi's own
    /// `artifacts: false` opt-out (SUBA-041) — executes every verify[] command for real, exactly
    /// as this crate did before G80.
    pub artifacts_dir: Option<PathBuf>,
    /// Whether, and as which executor, this run writes the live `_transcript.jsonl` — pi's
    /// `includeTranscript` gate (`subagent-runner.ts:872-878`, `execution.ts:1831-1840`) folded
    /// with the creator-known `source` (`:874` / `:1835`). `None` is `includeTranscript ===
    /// false`: no writer, no file, [`crate::exec::SingleResult::transcript_path`] stays `None`.
    /// `Some(source)` writes, PROVIDED [`Self::artifacts_dir`] is also `Some`: upstream's first
    /// two terms (`artifactsDir && artifactConfig?.enabled !== false`) are already folded into
    /// that field by both producers, so the writer exists iff both fields are `Some`.
    ///
    /// **[CYRUP-DELTA]** one enum-typed field in place of upstream's two facts. `RunOptions`
    /// carries no `artifact_config` (nothing on this struct names one), and `run_sync` has no
    /// other way to learn which executor it serves, so the source rides here beside the switch
    /// rather than as a second bool plus an out-of-band lookup.
    pub transcript: Option<crate::exec::child_transcript::TranscriptSource>,
    /// pi `options.onControlEvent` (`execution.ts:255`): the per-raise callback the ORCHESTRATOR
    /// installs (`createForegroundControlNotifier`, `subagent-executor.ts:1222-1229` @v0.34.0) to fan a
    /// raised event out to the notice channels. `None` (every non-tool caller, and tests) still
    /// records events on [`crate::exec::SingleResult::control_events`]; it just delivers none of them live.
    pub on_control_event: Option<crate::exec::control::ControlEventSink>,
    /// SUBA-008 — pi `options.turnBudget` (`runs/foreground/execution.ts:326`/`:399`/`:734`, resolved
    /// at `subagent-executor.ts:4928` from `effectiveParams.turnBudget ?? deps.config.turnBudget`
    /// after `applySingleAgentLaunchDefaults` has folded in the agent's own `turnBudget:`
    /// frontmatter): the assistant-TURN budget this run enforces.
    ///
    /// Already validated by [`crate::exec::turn_budget::resolve_turn_budget_config`], so `graceTurns`
    /// is defaulted and nothing downstream re-derives it. `None` means unbudgeted, which is every
    /// run that does not ask for one — upstream has no default budget.
    pub turn_budget: Option<crate::exec::turn_budget::ResolvedTurnBudget>,
    /// SUBA-073 — pi `resolvePermissionRules(ctx.config?.permissions, agentConfig.permissions)`
    /// (`async-execution.ts`, `api/preflight.ts`): the fully-merged permission policy (global
    /// `config.permissions` + this agent's own frontmatter, agent winning on conflict, `allow`
    /// entries stripped) this run's child receives. Resolved once by whichever call site has both
    /// the live extension config and the resolved agent in hand — [`crate::exec::permissions::resolve_permission_rules`]
    /// — and threaded here exactly like [`Self::turn_budget`], for the same reason: it has a
    /// global-config rung that a per-agent-persona projection ([`ResolvedAgentPersona`]) cannot
    /// re-derive on its own after crossing the hop-2 detached-runner process boundary.
    ///
    /// `None` means no policy at all — the pre-existing, permanently-unreachable state this item
    /// exists to make reachable.
    pub permission_rules: Option<crate::watchdog::permission_arbiter::PermissionRules>,
    /// SUBA-008 — pi `options.enforceHardTurnLimit` (`subagent-executor.ts:240`, `shared/types.ts:1648`):
    /// suppress the mid-tool-work deferral so the hard limit really terminates.
    ///
    /// `false` for every tool-driven run, matching upstream's optional field being absent; pi's only
    /// caller that sets it is the slash-command delegation adapter (`slash/delegation-adapters.ts:298`).
    pub enforce_hard_turn_limit: bool,
    /// SUBA-021 — pi `params.usageBudget` (`extension/schemas.ts:330`, threaded to the runner at
    /// `subagent-runner.ts:172`): the reported-consumption budget this run enforces.
    ///
    /// Already validated by [`crate::exec::usage_budget::validate_usage_budget_config`], so an
    /// invalid budget never reaches here — it is refused at the tool boundary with upstream's own
    /// text. `None` means unbudgeted, which is every run that does not ask for one: upstream has no
    /// default usage budget any more than it has a default turn budget.
    pub usage_budget: Option<crate::exec::usage_budget::UsageBudgetConfig>,
    /// SUBA-096 — the EFFECTIVE fast-mode flag for this run: pi `s.fast ?? params.fast ?? a.fast`
    /// (step > call > agent), already folded by the dispatch site. `true` makes
    /// [`crate::exec::build_attempt_spawn_plan`] check each attempt's model against
    /// [`crate::exec::FAST_MODE_ALLOWED_MODELS`] and hand the child
    /// [`crate::prompt_runtime::FAST_MODE_ENV`], which puts its provider requests on the priority
    /// service tier. `false` is every run that did not ask for it.
    pub fast: bool,
    /// SUBA-100 — the Herdr saved machine this run's child is placed on, RESOLVED at launch (pi
    /// `options.machine: HerdrMachineReference`, `execution.ts:382` @v0.68.0): the effective
    /// `step ?? call ?? agent` selector, validated against the catalog and settings before any run
    /// existed. `Some` makes [`crate::exec::run_sync`] launch the child in a herdr-owned pane on
    /// that machine ([`crate::placement::native`] / [`crate::placement::external`]); its `cwd` is
    /// the directory ON THE MACHINE, while [`Self::cwd`] stays the local runner cwd. `None` is a
    /// local run.
    pub machine: Option<crate::placement::HerdrMachineReference>,
    /// SCOPE_3j — the cached model-exclusion registry this run filters its ladder against and
    /// records retryable model failures into (pi `runs/shared/model-exclusions.ts`).
    ///
    /// Threaded here rather than reached through a `static` for the reason
    /// `crate::extension::executor` states for `completion_bus`/`workflow_resources`: a process
    /// global cannot be reset between sessions, and upstream's own store is scoped to the extension
    /// host, not the process. `Arc` because the same store is shared by every attempt of every
    /// concurrent run under one executor — it is the one field on this struct that is not `Copy` or
    /// cheaply cloned data, and cloning the `Arc` is the point.
    ///
    /// `None` means "no cross-run memory": nothing is filtered and nothing is recorded, which is
    /// exactly the behaviour every caller had before this field existed. That is the honest default
    /// for an embedder with no scratch root, and it keeps this field from silently turning a
    /// headless test into one that writes to a shared file.
    pub model_exclusions:
        Option<std::sync::Arc<crate::exec::model_exclusions::ModelExclusionStore>>,
    /// The `cyrup` binary this run's child re-execs, injected rather than resolved from the
    /// process environment. `None` means "nothing beyond what the environment says", so
    /// [`crate::spawn::resolve_spawn_command`] answers and R-SA-045's five-tier priority ladder
    /// is unchanged — exactly the shape `thinking_ceiling` above already uses.
    ///
    /// This crate is `#![forbid(unsafe_code)]` and the 2024 edition made `std::env::set_var`
    /// `unsafe`, so nothing here may move the process environment to point a run at a different
    /// binary. Supplying the command per-run is how a caller (an integration test wiring a
    /// scripted fixture, say) redirects ONE run without disturbing any other run in the process.
    /// [`crate::exec::spawn_plan`] also copies an injected binary into the child's
    /// `env_overlay`, so a grandchild that resolves its own command from its inherited
    /// environment still finds it.
    pub spawn_command: Option<crate::spawn::SpawnCommand>,

    /// Extra entries for the CHILD's environment — the foreground twin of
    /// `background::parent_anchor::detached_runner_env_overlay_with`.
    ///
    /// This is R2 tier 2 for the in-process spawn path: where a variable IS the mechanism (a child
    /// discovering a broker socket through `CYRUP_CODING_AGENT_DIR`, say), it belongs on the
    /// child's `Command`, never on this process. Layered onto `SpawnSpec::env_overlay`.
    ///
    /// Applied FIRST, so the crate's own identity, depth and child-role entries overwrite it. A
    /// caller may add to the child's environment; it may not rewrite the invariants that decide
    /// what the child is allowed to do.
    ///
    /// # Zero production callers, and why it keeps its place
    ///
    /// Every production spawn passes an empty map; `spawn_plan` layers the real values on top. It
    /// stays because it is R2 tier 2 in its purest form: a value that must reach a CHILD goes on
    /// the CHILD's `Command`, never on this process's environment — which is the one mechanism
    /// `std::env`'s own documentation endorses for a multi-threaded program. A test whose subject
    /// is what a child inherits has no other sound way to say it.
    ///
    /// It costs production no parameter and defaults to empty.
    pub child_env: std::collections::HashMap<String, String>,
    /// The PARENT's env seam for this run — the launching extension's
    /// `SubagentExtensionConfig::env_overrides`: a key present here is read from it (`None` =
    /// scrubbed), any other key from this process ([`Self::parent_env_var`]). The inherited
    /// capability ceiling (`CYRUP_SUBAGENT_CAPABILITY_CEILING_V1`) that
    /// [`crate::exec::spawn_plan`]'s preflight binds this run by is read through it, so a
    /// foreground launch is bound by exactly the ceiling the same extension's async launches
    /// (`SubagentExecutor::spawn_background_steps`) and its `list` read. Empty = the process
    /// environment only, which is what every non-extension caller (the detached runner, whose
    /// own environment IS its parent's hand-off) wants.
    pub parent_env_overrides: std::collections::BTreeMap<String, Option<String>>,
}

impl RunOptions {
    /// `key` through [`Self::parent_env_overrides`], then this process.
    #[must_use]
    pub fn parent_env_var(&self, key: &str) -> Option<String> {
        match self.parent_env_overrides.get(key) {
            Some(pinned) => pinned.clone(),
            None => std::env::var(key).ok(),
        }
    }
}

/// A live per-line sink installed via [`RunOptions::live_events`]: [`crate::exec::run_sync`]'s per-attempt driver
/// hands every complete raw NDJSON stdout line to it as the line is read, BEFORE this crate parses
/// or folds the line, so a caller (the background runner) can parse it into its OWN telemetry event
/// vocabulary without this module depending on that caller. Cheap to clone (an `Arc`); a runtime
/// callback with no serializable content, so it is never persisted with the rest of [`RunOptions`].
#[derive(Clone)]
pub struct LiveEventSink {
    /// The child's raw NDJSON stdout lines.
    lines: LiveEventCallback,
    /// PARENT-side attempt notes — see [`LiveEventSink::emit_note`].
    ///
    /// `None` for a sink that only cares about child output (the background telemetry forwarder),
    /// in which case notes are dropped.
    notes: Option<LiveEventCallback>,
    /// PARENT-side observations about the child PROCESS itself — see
    /// [`LiveEventSink::emit_writer_process`].
    ///
    /// `None` for every sink that has no process-terminal candidate to build (the foreground path,
    /// and every test), in which case the observations are dropped.
    writer_processes: Option<WriterProcessCallback>,
    /// SUBA-141 — the external-CLI runner's live process hook — see
    /// [`LiveEventSink::emit_external_process`]. `None` drops the updates.
    external_processes: Option<ExternalProcessCallback>,
}

/// The [`ExternalProcessUpdate`] callback half of [`LiveEventSink`].
type ExternalProcessCallback = std::sync::Arc<dyn Fn(ExternalProcessUpdate) + Send + Sync>;

/// SUBA-141 — one live report from the external-CLI runner about its foreign process: pi's
/// `input.onProcess?.(externalProcess)` (`external-cli-runner.ts:348,399` @v0.71.0), which the
/// async runner publishes onto the step's `status.json` entry as `externalProcess`
/// (`subagent-runner.ts:2247-2251`).
///
/// Carries the launch's runner descriptor beside the process. The runner already declared it on
/// the pending step ([`crate::background::flat_index::declare_step_runner`], pi `runner:
/// externalRunnerStatus(task.runner)`, `subagent-runner.ts:1918`); the telemetry fold fills it
/// only on a step that has none, so a step the declaration could not resolve still reads as an
/// external-CLI step once its process exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalProcessUpdate {
    /// The launch's published runner descriptor.
    pub runner: crate::runner::status::ExternalCliRunnerStatus,
    /// The process as it stands: the spawn report (pid, start, log paths) or the close report
    /// (exit, duration, byte counts).
    pub process: crate::runner::status::ExternalProcessStatus,
}

/// One installed live-event callback. Named so [`LiveEventSink`]'s fields do not each have to
/// spell the full `Arc<dyn Fn…>` out.
type LiveEventCallback = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

/// The [`WriterProcessObservation`] callback half of [`LiveEventSink`].
type WriterProcessCallback = std::sync::Arc<dyn Fn(WriterProcessObservation) + Send + Sync>;

/// One PARENT-side fact about a step's writer CHILD PROCESS, reported as it happens so the
/// background runner can assemble this step's
/// [`WriterProcessLedger`](crate::background::process_terminal::WriterProcessLedger).
///
/// The two arms are reported at deliberately different moments — see that type's doc for why the
/// gap between them is the whole point.
#[derive(Clone, Debug)]
pub enum WriterProcessObservation {
    /// A real OS child was launched for this step. Reported at the spawn, BEFORE anything can be
    /// observed about it, so a child whose close is never seen still raises the expected count.
    ///
    /// `pid` is the child's, when the platform reports one. It is what the background runner's
    /// session lease records as
    /// [`WriterUpdate::Running`](crate::background::session_lease::WriterUpdate::Running) — the
    /// state the lease's fourth staleness rung (`session-lease.ts:179-180`) probes before it will
    /// let a dead owner's lease be reclaimed. `None` (a child already reaped before `id()` was
    /// asked) leaves the lease in `spawning`, which is NEVER stale: the safe direction, and the
    /// same one the count itself takes.
    Launched {
        /// The launched child's pid.
        pid: Option<u32>,
    },
    /// A launched child's close was observed, with its exit code, its POSIX signal name and a
    /// verdict about whether its whole process GROUP was seen torn down.
    Closed(Box<crate::background::process_terminal::ProcessInstanceExit>),
}

impl std::fmt::Debug for LiveEventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LiveEventSink(..)")
    }
}

impl LiveEventSink {
    /// Wrap a raw-line callback as a cheaply-cloneable sink.
    #[must_use]
    pub fn new(sink: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            lines: std::sync::Arc::new(sink),
            notes: None,
            writer_processes: None,
            external_processes: None,
        }
    }

    /// SUBA-141 — also route the external-CLI runner's live process reports to `sink`
    /// (additive; a sink without one drops them). Installed by the background runner, which
    /// publishes each report onto the step's `status.json` entry.
    #[must_use]
    pub fn with_external_process_sink(
        mut self,
        sink: impl Fn(ExternalProcessUpdate) + Send + Sync + 'static,
    ) -> Self {
        self.external_processes = Some(std::sync::Arc::new(sink));
        self
    }

    /// Deliver one external-process report to the installed callback, if there is one.
    pub fn emit_external_process(&self, update: ExternalProcessUpdate) {
        if let Some(sink) = self.external_processes.as_ref() {
            sink(update);
        }
    }

    /// Also route PARENT-side writer-process observations to `sink` (additive; a sink without one
    /// drops them).
    ///
    /// Installed only by the background runner, which is the only caller that has a
    /// process-terminal candidate to assemble. This is the transport by which the pid, exit status
    /// and process-group verdict of a step's real OS child — facts that exist ONLY inside
    /// [`crate::exec::run_sync`]'s attempt loop — reach the runner that must prove the run's
    /// processes are gone.
    ///
    /// # `[CYRUP-DELTA]` — upstream has no such channel because it has nothing to send
    ///
    /// pi's children run INSIDE the runner process (`subagent-runner.ts:5169`), so its candidate's
    /// `writers` map is written all-empty and its `expectedWriters` all-zero
    /// (`:5168-5190`). cyrup's children are real OS processes in their own process groups, so this
    /// channel carries real
    /// [`ProcessInstanceExit::PiWriter`](crate::background::process_terminal::ProcessInstanceExit::PiWriter)
    /// records and the `process-tree-unverified` / `writer-close-unverified` rungs of
    /// `finalizeProcessTerminal` become live verdicts instead of arms nothing can reach.
    #[must_use]
    pub fn with_writer_process_sink(
        mut self,
        sink: impl Fn(WriterProcessObservation) + Send + Sync + 'static,
    ) -> Self {
        self.writer_processes = Some(std::sync::Arc::new(sink));
        self
    }

    /// Deliver one writer-process observation to the installed callback, if there is one.
    pub fn emit_writer_process(&self, observation: WriterProcessObservation) {
        if let Some(sink) = self.writer_processes.as_ref() {
            sink(observation);
        }
    }

    /// `sink`, which also hands its lines to `more`; or one for `more` alone.
    #[must_use]
    pub fn and_lines(sink: Option<Self>, more: impl Fn(&str) + Send + Sync + 'static) -> Self {
        let Some(mut sink) = sink else {
            return Self::new(more);
        };
        let first = std::sync::Arc::clone(&sink.lines);
        sink.lines = std::sync::Arc::new(move |line: &str| {
            first(line);
            more(line);
        });
        sink
    }

    /// Also route PARENT-side attempt notes to `sink` (additive; a sink without one drops them).
    #[must_use]
    pub fn with_note_sink(mut self, sink: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.notes = Some(std::sync::Arc::new(sink));
        self
    }

    /// Deliver one raw NDJSON stdout line to the installed callback.
    pub fn emit(&self, raw_line: &str) {
        (self.lines)(raw_line);
    }

    /// Deliver one PARENT-side attempt note (a model-fallback or startup-retry note) to the live
    /// progress surface.
    ///
    /// Notes are the one thing on that surface that does NOT come from the child: pi seeds each
    /// attempt's progress ring with them at construction (`recentOutput: [...shared.attemptNotes]`,
    /// `runs/foreground/execution.ts:432`) and streams that same `progress` object through
    /// `fireUpdate()` for the whole attempt. They are the only explanation the user ever gets for
    /// why a run was relaunched, and they must arrive DURING the relaunched attempt — a settled
    /// snapshot cannot carry them, because `compactCompletedProgress` (`shared/utils.ts:330-347`,
    /// ported at [`crate::tui::events::LiveProgressSnapshot::compact_completed`]) empties
    /// `recent_output` as one of its two growth terms.
    ///
    /// cyrup's live surface folds the child's raw NDJSON rather than sharing pi's one mutable
    /// `progress` object, so a parent-side note has no child line to ride in on — hence this second,
    /// explicit channel. [CYRUP-DELTA: transport only; the note text, its timing and the ring it
    /// lands in are pi's.]
    pub fn emit_note(&self, note: &str) {
        if let Some(notes) = &self.notes {
            notes(note);
        }
    }
}

/// One row of a completed run's per-attempt history, re-exported under `exec`'s own namespace so
/// callers of `run_sync` never need to import `exec::fallback` directly for this shape (one
/// canonical owner: [`crate::exec::fallback::ModelAttempt`]).
pub use crate::exec::fallback::ModelAttempt as RunModelAttempt;

/// `{text, expandedText}` tool-call preview (R-SA-043), re-exported under `exec`'s own namespace so
/// callers of `run_sync` (and consumers of [`crate::exec::SingleResult::tool_calls`]) never need to import
/// `exec::tool_call_summary` directly (one canonical owner: [`crate::exec::tool_call_summary::ToolCallSummary`]).
pub use crate::exec::tool_call_summary::ToolCallSummary;

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]

    use super::*;

    // ---- T0.1 (C13): ResolvedAgentPersona is the serializable plan-time projection that lets a
    // chain/parallel/background step dispatch the REAL named persona instead of a placeholder. ----

    #[test]
    fn resolved_agent_persona_round_trips_through_json_preserving_every_field() {
        let persona = ResolvedAgentPersona {
            launcher: None,
            model_is_settings_default: false,
            default_tool_timeout_ms: None,
            inherit_global_context: true,
            machine: None,
            mutation_tools: Some(vec!["apply_patch".to_string()]),
            name: "reviewer".to_string(),
            model: Some(ModelId::from("reviewer-model")),
            model_provider: None,
            fallback_models: vec![ModelId::from("backup-model")],
            thinking: Some("high".to_string()),
            system_prompt_mode: SystemPromptMode::Append,
            system_prompt_body: "You are the REVIEWER persona.".to_string(),
            tools: Some(vec![ToolRef::Builtin("read".to_string())]),
            exclude_tools: vec!["bash".to_string()],
            allowed_agents: None,
            allow_nested_subagents: Some(true),
            extensions: Some(vec!["./allowed-ext.ts".to_string()]),
            subagent_only_extensions: vec!["./child-tool.ts".to_string()],
            output: None,
            inherit_project_context: true,
            inherit_skills: false,
            skills: vec!["accessibility".to_string(), "deslop".to_string()],
            max_subagent_depth: Some(1),
            default_context: None,
            memory: None,
            tool_budget: None,
            runner: Some(crate::runner::AgentRunnerConfig::ExternalCli(
                crate::runner::ExternalCliRunner {
                    adapter: Some(crate::runner::contract::AdapterId::ClaudeCode),
                    command: "claude".to_string(),
                    args: Vec::new(),
                    prompt_delivery_stdin: false,
                    capabilities: None,
                },
            )),
            acceptance_role: None,
            default_acceptance: None,
            file_path: None,
        };
        let json = serde_json::to_string(&persona).expect("serialize");
        let back: ResolvedAgentPersona = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(
            back, persona,
            "the persona must survive a RunnerConfig JSON round-trip intact"
        );
    }

    /// SUBA-101 — a persona serialized before `inheritGlobalContext` existed reads it as its own
    /// `inheritProjectContext` (upstream's legacy rule, `async-resume.ts:368` @v0.68.0, and what
    /// the pre-field child actually did), and a recorded value always wins. Driven through a JSON
    /// string, the form the runner reads its `runner-config.json` in.
    ///
    /// *Gutted by*: dropping the `object.insert("inheritGlobalContext", …)` in the `Deserialize`
    /// impl (the legacy `project = true` persona reads `false` and loses its global context).
    #[test]
    fn a_pre_field_persona_reads_global_context_as_its_project_flag() {
        let def = crate::discovery::frontmatter::parse_agent_file(
            "---\nname: legacy\ndescription: d\n---\n\nBody\n",
            crate::discovery::types::AgentSource::User,
            std::path::Path::new("/legacy.md"),
        )
        .expect("parses");
        for project in [true, false] {
            let mut persona = ResolvedAgentPersona::from_agent_definition(&def);
            persona.inherit_project_context = project;
            persona.inherit_global_context = !project;
            let mut value = serde_json::to_value(&persona).expect("serialize");
            assert_eq!(value["inheritGlobalContext"], serde_json::json!(!project));
            let current: ResolvedAgentPersona =
                serde_json::from_str(&value.to_string()).expect("deserialize");
            assert_eq!(
                current, persona,
                "a recorded value wins over the project flag"
            );

            value
                .as_object_mut()
                .expect("an object")
                .remove("inheritGlobalContext");
            let legacy: ResolvedAgentPersona =
                serde_json::from_str(&value.to_string()).expect("a pre-field persona reads");
            assert_eq!(
                legacy.inherit_global_context, project,
                "absent => inheritProjectContext ({project})"
            );
        }
        let malformed = serde_json::json!({"name": 3}).to_string();
        assert!(
            serde_json::from_str::<ResolvedAgentPersona>(&malformed).is_err(),
            "the derived shape checks still run"
        );
    }

    #[test]
    fn to_agent_config_stamps_the_live_depth_and_reproduces_the_persona() {
        let persona = ResolvedAgentPersona {
            launcher: None,
            model_is_settings_default: false,
            default_tool_timeout_ms: None,
            inherit_global_context: true,
            machine: None,
            mutation_tools: Some(vec!["apply_patch".to_string()]),
            name: "reviewer".to_string(),
            model: Some(ModelId::from("reviewer-model")),
            model_provider: None,
            fallback_models: vec![ModelId::from("backup-model")],
            thinking: Some("high".to_string()),
            system_prompt_mode: SystemPromptMode::Append,
            system_prompt_body: "You are the REVIEWER persona.".to_string(),
            tools: Some(vec![ToolRef::Builtin("read".to_string())]),
            exclude_tools: vec!["bash".to_string()],
            allowed_agents: None,
            allow_nested_subagents: Some(true),
            extensions: Some(vec!["./allowed-ext.ts".to_string()]),
            subagent_only_extensions: vec!["./child-tool.ts".to_string()],
            output: None,
            inherit_project_context: true,
            inherit_skills: false,
            skills: vec!["accessibility".to_string()],
            max_subagent_depth: Some(1),
            default_context: None,
            memory: None,
            tool_budget: None,
            runner: Some(crate::runner::AgentRunnerConfig::ExternalCli(
                crate::runner::ExternalCliRunner {
                    adapter: Some(crate::runner::contract::AdapterId::ClaudeCode),
                    command: "claude".to_string(),
                    args: Vec::new(),
                    prompt_delivery_stdin: false,
                    capabilities: None,
                },
            )),
            acceptance_role: None,
            default_acceptance: None,
            file_path: None,
        };
        let live_depth = DepthEnvelope {
            current_depth: 1,
            max_depth: 3,
        };
        let cfg = persona.to_agent_config(live_depth);

        // The persona's own fields reach the execution-ready config verbatim — this is what makes
        // `## reviewer` actually run the reviewer (real system prompt, model, guard, tools, thinking,
        // extensions, and inherit flags).
        assert_eq!(cfg.name, "reviewer");
        assert_eq!(cfg.system_prompt_body, "You are the REVIEWER persona.");
        assert_eq!(cfg.system_prompt_mode, SystemPromptMode::Append);
        assert_eq!(
            cfg.model.as_ref().map(ModelId::as_str),
            Some("reviewer-model")
        );
        assert_eq!(cfg.fallback_models, vec![ModelId::from("backup-model")]);
        // SUBA-101/102 — the hop-2 dispatch reconstitutes both from the persona.
        assert!(cfg.inherit_global_context);
        assert_eq!(cfg.mutation_tools, Some(vec!["apply_patch".to_string()]));
        assert_eq!(cfg.tools, Some(vec![ToolRef::Builtin("read".to_string())]));
        assert_eq!(cfg.max_subagent_depth, Some(1));
        assert_eq!(cfg.thinking, Some("high".to_string()));
        assert_eq!(cfg.extensions, Some(vec!["./allowed-ext.ts".to_string()]));
        assert_eq!(
            cfg.subagent_only_extensions,
            vec!["./child-tool.ts".to_string()]
        );
        assert_eq!(cfg.runner, persona.runner);
        assert!(cfg.inherit_project_context);
        assert!(!cfg.inherit_skills);
        // The persona's own `skills` list reaches the execution config so a chain/parallel/background
        // step injects the SAME `<available_skills>` block the single-run path does.
        assert_eq!(cfg.skills, vec!["accessibility".to_string()]);
        // The depth is the caller-stamped live envelope, not a plan-time value.
        assert_eq!(cfg.depth, live_depth);
    }

    /// SUBA-101/102 — every production conversion carries both keys: definition -> `AgentConfig`
    /// (the foreground single path), definition -> persona (the plan-time map every
    /// chain/parallel/fanout/background step dispatches from) -> `AgentConfig`. Mutation killed:
    /// restoring any one of the six `false`/`None` placeholders.
    #[test]
    fn inherit_global_context_and_mutation_tools_survive_every_projection() {
        let agent = crate::discovery::frontmatter::parse_agent_file(
            "---\nname: keeper\ndescription: d\ninheritGlobalContext: true\nmutationTools: apply_patch\n---\n\nBody\n",
            crate::discovery::types::AgentSource::Project,
            std::path::Path::new("/keeper.md"),
        )
        .expect("parses");
        let depth = DepthEnvelope {
            current_depth: 0,
            max_depth: 2,
        };
        let direct = AgentConfig::from_agent_definition(&agent, depth);
        assert!(direct.inherit_global_context);
        assert_eq!(direct.mutation_tools, Some(vec!["apply_patch".to_string()]));
        let persona = resolve_step_agent_config(&agent);
        assert!(persona.inherit_global_context);
        assert_eq!(
            persona.mutation_tools,
            Some(vec!["apply_patch".to_string()])
        );
        let via_persona = persona.to_agent_config(depth);
        assert!(via_persona.inherit_global_context);
        assert_eq!(
            via_persona.mutation_tools,
            Some(vec!["apply_patch".to_string()])
        );
    }
}
