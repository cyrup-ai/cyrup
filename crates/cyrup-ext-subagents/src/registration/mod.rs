//! Extension registration (native `NativeExtension`, tool + 12 slash commands + doctor
//! diagnostics), config-schema layering (`config.json` + `cyrup-config` settings), and durable
//! persistence (func-SA §5.6; arch-SA §3.8/§4.6/§6.8).
//!
//! This file owns the **shared config types and settings-precedence resolution** consumed by
//! every other subsystem in this crate (R-SA-126..143's data-model surface): [`SubagentExtensionConfig`]
//! (the `config.json`-backed extension-level knobs, func-SA §4.7), [`SubagentsSettingsView`] (the
//! namespaced `subagents` slice of `cyrup-config::Settings`, func-SA §4.7), [`HookSpec`] (the
//! worktree-setup-hook external-command descriptor, func-SA §4.7), and [`resolve_effective_config`]
//! (the five-tier precedence walk fixed by R-SA-133).
//!
//! Slash-command descriptors ([`registration::slash_commands`](super)) are a separate, later phase
//! of this crate's build-out and are **not** implemented in this file — they consume the types
//! defined here but live in their own sibling module (`registration/slash_commands.rs`), which does
//! not exist yet as of this phase; this file does not declare a `pub mod` item for it. The crate's
//! `extension.rs` façade (also a later phase) is the eventual sole caller of
//! [`resolve_effective_config`] at spawn/dispatch time.
//!
//! [`profiles`] (named model-tier profiles, R-SA-141/142), [`doctor`] (`/subagents-doctor`'s
//! concurrent check runner, R-SA-131), and [`cost`] (`/subagent-cost`'s recursive dual-shape usage
//! accounting, R-SA-140) **are** implemented and declared below — each is its own phase's
//! deliverable, not deferred.
//!
//! # R-SA-133: layered config resolution precedence
//!
//! Config resolution layers, in this **exact** precedence (highest wins):
//!
//! 1. **Inline per-call tool/slash-command overrides** — a caller-supplied value for this one
//!    invocation (e.g. `model=...` on `/run`, or a `subagent` tool-call parameter).
//! 2. **`subagents.agentOverrides.<name>`/`subagents.defaultModel`** from the layered
//!    agent-`settings.json` pair — project (`<project_root>/.cyrup/agents/settings.json`) beats
//!    user (`~/.cyrup/agents/settings.json`), pi `agents/agents.ts:924-931` @v0.43.0 — as
//!    resolved by [`crate::discovery::load_layered_subagent_settings`] and viewed through
//!    [`SubagentsSettingsView`]. SUBA-071: this is the crate's ONLY settings store; it is not
//!    `cyrup-config`'s `~/.cyrup/agent/settings.json`, which this crate never reads.
//! 3. **`config.json`'s** `maxSubagentSpawnsPerSession`/`globalConcurrencyLimit`/etc. —
//!    [`SubagentExtensionConfig`].
//! 4. **Agent-frontmatter defaults** — `AgentDefinition`'s own parsed fields
//!    (`crate::discovery::types::AgentDefinition`).
//! 5. **Hardcoded extension defaults** — [`SubagentExtensionConfig::default`]'s constant values.
//!
//! [`resolve_effective_config`] and its field-level sibling [`resolve_field`] implement this walk
//! as a single, explicit, testable precedence chain — never five separately-scattered `.or_else`
//! call sites that could silently drift out of order. Every field this crate resolves through the
//! five tiers (model, max-depth, concurrency limits, etc.) is expected to route through
//! [`resolve_field`] (or the whole-config convenience wrapper [`resolve_effective_config`]) rather
//! than re-deriving its own precedence chain.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::discovery::types::AgentOverrideConfig;

pub mod authority;
pub mod cost;
pub mod doctor;
pub mod guide;
pub mod profiles;
pub mod prompt_workflows;
pub mod resources;
pub mod slash_commands;
pub(crate) mod subagents_admin;
pub mod tool_description;

// -------------------------------------------------------------------------------------------
// SubagentExtensionConfig (func-SA §4.7; arch-SA §3.8) — tier 3 of R-SA-133
// -------------------------------------------------------------------------------------------

/// The `config.json`-backed extension-level configuration (func-SA §4.7 `SubagentExtensionConfig`;
/// arch-SA §3.8). This is tier **3** of R-SA-133's five-tier precedence — below inline call
/// overrides and `subagents.*` settings, above agent-frontmatter defaults and this struct's own
/// hardcoded [`Default`] values.
///
/// Persisted via `background::atomic::write_atomic_json` (R-SA-135, same shared atomic-write
/// primitive `status.json`/`meta.json` use — this type only defines the shape; the read/write I/O
/// itself is owned by a later phase of this crate's build-out, `registration`'s own persistence
/// helpers, not this file).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubagentExtensionConfig {
    /// When `true`, a `subagent` tool call / slash command with no explicit `--bg`/foreground
    /// choice defaults to background (async) execution rather than foreground.
    ///
    /// **An OMITTED `asyncByDefault` key backgrounds** — pi `resolveAsyncByDefault`
    /// (`config.ts:222-224`) is `config.asyncByDefault !== false`, so only the literal `false`
    /// opts out. See this field's seed in [`SubagentExtensionConfig::default`]; a plain `bool`
    /// reproduces pi's tri-state exactly because absent and `true` both mean background.
    pub async_by_default: bool,
    /// When `true`, forces every **top-level** (directly orchestrator-invoked, not nested) run to
    /// async execution regardless of `async_by_default` or an inline per-call override — a
    /// stricter knob than `async_by_default` alone.
    pub force_top_level_async: bool,
    /// Process-wide cap on concurrently-running subagent child processes across all tracked runs
    /// (foreground + background combined). Default 20 (func-SA §4.7).
    pub global_concurrency_limit: u32,
    /// Cap on the total number of subagent spawns permitted within one orchestrator session,
    /// across every run mode. Default 40 (func-SA §4.7).
    pub max_subagent_spawns_per_session: u32,
    /// CFG-067 — pi `ExtensionConfig.maxSubagentSpawnsPerRun?` (`shared/types.ts:2550` @v0.64.0):
    /// the cap on subagent spawns within ONE RUN's whole subtree, the middle rung of
    /// [`crate::exec::run_fanout_budget::resolve_max_spawns_per_run`]'s
    /// `env -> config -> default(64)` ladder.
    ///
    /// `None` (the key absent) is NOT "unlimited" — it falls through to the next rung, exactly as
    /// pi's `normalizeMaxSubagentSpawnsPerRun` drops any value that is not `> 0`. This is the
    /// opposite of the per-SESSION sibling above, where `0` DOES mean unlimited; the asymmetry is
    /// upstream's and is documented at both resolvers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_subagent_spawns_per_run: Option<u32>,
    /// Top-level parallel fan-out limits, as a NESTED object matching pi's
    /// `ExtensionConfig.parallel?: { maxTasks?, concurrency? }` (shared/types.ts:1715-1718/1771) — NOT two
    /// flat `parallelMaxTasks`/`parallelConcurrency` keys. Read via the [`Self::parallel_max_tasks`]
    /// / [`Self::parallel_concurrency`] accessors, which fall back to pi's defaults (8 / 4) when the
    /// object, or a field within it, is omitted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel: Option<TopLevelParallelConfig>,
    /// Live-control notice thresholds/channels — pi `ExtensionConfig.control?: ControlConfig`
    /// (shared/types.ts:160-169/1764). Feeds the control-notice state machine (`tui/notices.rs`); a resolved
    /// view is produced by pi's `resolveControlConfig`. `None` = every threshold defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control: Option<ControlConfig>,
    /// Chain-specific extension config — pi `ExtensionConfig.chain?: { dynamicFanout?: { maxItems? } }`
    /// (shared/types.ts:1720-1724/1772): the per-run cap on how many items a dynamic fan-out may expand to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chain: Option<ExtensionChainConfig>,
    /// SCOPE_3j — pi `ExtensionConfig.modelExclusions?: { defaultTtlMs?: number }`
    /// (`shared/types.ts:2560-2563`, field `:2628`): how long a recorded model failure keeps that
    /// model out of the fallback ladder.
    ///
    /// Absent is NOT "no exclusions" and not "unlimited" — it falls through to
    /// [`crate::exec::model_exclusions::DEFAULT_MODEL_EXCLUSION_TTL_MS`] (24 h), the same
    /// absent-falls-to-the-next-rung shape `max_subagent_spawns_per_run` above has. Setting the key
    /// is ALSO what arms retroactive shortening: pi's `shortenExisting` is
    /// `config.modelExclusions?.defaultTtlMs !== undefined` (`extension/config.ts:239`), never a
    /// bare `true`, so lowering the TTL takes effect on entries already on disk while the built-in
    /// default never rewrites anything.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_exclusions: Option<ModelExclusionsConfig>,
    /// SCOPE_9 — pi `ExtensionConfig.maxActiveAsyncRunsPerSession?: number` (validated
    /// `extension/config.ts:164-168` @v0.66.0, resolved by `resolveMaxActiveAsyncRunsPerSession`,
    /// `active-async-capacity.ts:80-83`): the cap on how many TOP-LEVEL async runs one
    /// orchestrator SESSION may have in flight at once.
    ///
    /// `None` (the key absent) and `Some(0)` BOTH mean unlimited — upstream's resolver maps a
    /// non-integer, a negative AND `0` to `undefined`, and `acquireActiveAsyncCapacity` returns
    /// `undefined` (claims nothing at all) for an `undefined` limit. Same asymmetry as
    /// [`Self::max_subagent_spawns_per_session`] above, opposite to
    /// [`Self::max_subagent_spawns_per_run`]; all three are documented at their resolvers.
    ///
    /// Distinct from [`Self::global_concurrency_limit`], which is a PROCESS-wide cap on concurrent
    /// child processes across every run mode. This one is per session, counts only top-level async
    /// runs, and is durable on disk — which is what lets two cyrup instances sharing a working
    /// directory stop consuming each other's headroom.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_active_async_runs_per_session: Option<u32>,
    /// SCOPE_9 — pi `ExtensionConfig.capacity?: { abandonedSlotReleaseAfterMs?: number | false }`
    /// (validated `extension/config.ts:86-98` @v0.66.0).
    ///
    /// A nested object rather than a flat key, matching upstream's shape and this struct's own
    /// house style for optional knobs ([`Self::parallel`], [`Self::chain`],
    /// [`Self::model_exclusions`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<CapacityConfig>,
    /// Proactive skill-subagent suggestion config — pi
    /// `ExtensionConfig.proactiveSkillSubagents?: ProactiveSkillSubagentsConfig | false`
    /// (shared/types.ts:1726-1731 interface, :1779 field): an object of tuning knobs, or the literal `false` to disable the
    /// feature entirely.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proactive_skill_subagents: Option<ProactiveSkillSubagents>,
    /// Default directory new subagent session files are written under, when neither an inline
    /// call override nor an agent-frontmatter default supplies one. `None` defers to this crate's
    /// own computed default (owned by `exec`/`background`, not this type).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_session_dir: Option<PathBuf>,
    /// In-process override for the binary this extension's runs re-exec, mirroring
    /// [`crate::exec::agent_config::RunOptions::spawn_command`]. `None` — the only value a
    /// deserialized config can ever hold — means "resolve from the environment", so every
    /// installed configuration behaves exactly as it did before this field existed.
    ///
    /// `#[serde(skip)]` is load-bearing twice over. [`crate::spawn::SpawnCommand`] derives no
    /// serde impls, and more importantly a value read out of `config.json` that could repoint
    /// WHICH EXECUTABLE a subagent spawns would be a genuine hazard: this override exists for a
    /// caller that already holds the process (an integration test wiring a scripted fixture, say),
    /// never for a file the process merely reads.
    ///
    /// # What this reaches, and what it does not
    ///
    /// Two paths honour it, both in THIS process:
    ///
    /// - the foreground single run, carried into its `RunOptions` by
    ///   [`crate::extension::SubagentExecutor`]'s prologue alongside the
    ///   `turn_budget`/`permission_rules` it already resolves from the same config snapshot; and
    /// - foreground chain and parallel steps, whose walk takes its OWN snapshot of this config
    ///   and hands the value to `ExecSingleStepExecutor::foreground`. The two paths resolve it
    ///   independently; neither feeds the other.
    ///
    /// **No detached or background spawn honours it** — `spawn_background_steps` and
    /// `spawn_detached_runner` alike. Those children are separate processes that resolve their own
    /// command through [`crate::spawn::resolve_spawn_command`] against the environment they
    /// inherited, and the `RunnerConfig` driving them crosses that boundary as JSON, which carries
    /// no [`crate::spawn::SpawnCommand`]. Setting this field for such a run is inert: to redirect a
    /// detached child, set [`crate::spawn::SUBAGENT_BINARY_ENV_VAR`] (and, for leading argv,
    /// [`crate::spawn::SUBAGENT_BINARY_ARGS_ENV_VAR`]) in the environment it will inherit.
    ///
    /// # Zero production callers, and why it keeps its place
    ///
    /// Production redirects a child through [`crate::spawn::SUBAGENT_BINARY_ENV_VAR`]. This exists
    /// so an in-process caller need not move that variable on a process every concurrent test
    /// shares — which is the mutation this crate cannot make at all
    /// (`#![forbid(unsafe_code)]` plus edition 2024's `unsafe set_var`). It costs production no
    /// parameter, defaults to `None`, and is `#[serde(skip)]`.
    #[serde(skip)]
    pub spawn_command: Option<crate::spawn::SpawnCommand>,

    /// Where this extension's runs resolve paths: home, agent dir, and the two independent
    /// scratch roots ([`crate::paths::Roots`]).
    ///
    /// # Not an `Option`, and that is the point
    ///
    /// This replaced `home_root: Option<PathBuf>`, which was not a resolved root but a DEFERRED
    /// one: `None` meant "go read the environment", in the callee, four separate times. That is how
    /// this crate came to hold ladders that disagreed while `paths`' own module doc claimed there
    /// was one, and it is why the deferred form could not be tested — no test ever exercised the
    /// `None` arm, because every test supplied a root. A resolved value cannot drift from itself.
    ///
    /// # What it reaches, and what it does not
    ///
    /// Reaches every path this crate derives: the run-artifact roots
    /// (`background::run_artifact_roots_in` and the `default_async_root_in` /
    /// `default_results_dir_in` / `resolve_background_storage_roots` helpers every executor call
    /// site goes through), the user-scope discovery roots, the wait tool's own resolution, and the
    /// nested-events tree.
    ///
    /// **A detached run IS governed by it — the roots cross, the resolver does not.**
    /// `spawn_background_steps` resolves both roots in THIS process and hands them to the runner as
    /// absolute paths in `RunnerConfig::async_root`/`results_dir`, so the child writes where this
    /// value says without re-deriving them. Anything the child derives for ITSELF still comes from
    /// its own environment, which is why `detached_runner_env_overlay_with` puts `CYRUP_HOME` on
    /// the child's `Command` — the tier-2 mechanism, set on the child, never on this process.
    ///
    /// It does NOT reach the `~`-expansion sites that anchor a USER-supplied path against the real
    /// home on purpose, nor any other crate's resolver.
    ///
    /// [`Default`] is [`crate::paths::Roots::from_env`], so a deserialized `config.json` behaves
    /// exactly as it did before this field existed. `crates/cyrup/src/subagent_config.rs` sets it
    /// explicitly at startup from the layout the binary already resolved, which is the production
    /// path.
    ///
    /// `#[serde(skip)]` for the reason [`Self::spawn_command`] carries it: a `config.json` able to
    /// relocate where a run writes its artifacts is a hazard, and this value exists for a caller
    /// that already holds the process.
    #[serde(skip)]
    pub roots: crate::paths::Roots,

    /// Pinned answers for the environment lookups this extension routes through an injectable
    /// resolver — the `&dyn Fn(&str) -> Option<String>` convention 26 functions in this crate
    /// already take.
    ///
    /// `Some(value)` answers that value; **`None` answers "unset"**, which is the case that makes
    /// this field earn its place: a caller that must prove a gate's behaviour has to be able to
    /// SCRUB an ambient variable, not merely set its own. `CYRUP_INTERCOM` is the live example —
    /// it is a documented product opt-in exported on developer machines and CI runners, and
    /// `intercom_supervisor_channel_available` reads it at `init` time, so a value inherited from
    /// the surrounding shell silently changes which tools get registered.
    ///
    /// This is the in-process twin of the `env_overlay` handed to a DETACHED child
    /// (`detached_runner_env_overlay_with`): both are "a map applied over the inherited
    /// environment", one for a child's `Command` and one for this process's own resolvers. Neither
    /// mutates anything global, which is why no `unsafe` is involved on either side.
    ///
    /// It shadows lookups ONLY where a resolver takes the injected closure. A direct
    /// `std::env::var` elsewhere is unaffected — deliberately: this is an injection point, not a
    /// process-wide environment shim.
    ///
    /// `#[serde(skip)]` for the reason [`Self::spawn_command`] and [`Self::roots`] carry it: a
    /// `config.json` able to rewrite what the process believes its environment says is a hazard.
    ///
    /// # Zero production callers, and why it keeps its place
    ///
    /// Nothing in the shipped binary sets this. It stays because it is the only mechanism that can
    /// answer **unset**, and proving a gate's behaviour against an ambient product opt-in requires
    /// exactly that: `CYRUP_INTERCOM` is exported on developer machines and CI runners, so a value
    /// inherited from the surrounding shell silently changes which tools get registered. No
    /// `Command::env` reaches an in-process resolver, and no set-only helper can scrub.
    ///
    /// The cost this crate's constraint actually names is what production code has to READ. This
    /// field adds no parameter to any production signature, defaults to empty, and is
    /// `#[serde(skip)]`, so a reader who never sets it never encounters it. That is the distinction
    /// from the `home_root` this struct used to carry, which put an `Option<&Path>` into 19
    /// production signatures and left four environment reads alive behind it.
    #[serde(skip)]
    pub env_overrides: std::collections::BTreeMap<String, Option<String>>,

    /// More of the environment of every process that runs a subagent, in the foreground and in the
    /// background. For what an editor gives a chat, which its subagents get too. Never read from a
    /// file, for the reason [`Self::env_overrides`] is not.
    #[serde(skip)]
    pub child_env: std::collections::BTreeMap<String, String>,

    /// The agents of an editor. When there are any, they are the only ones: it names the roles that
    /// go with its own tools.
    #[serde(skip)]
    pub client_agents: Vec<crate::discovery::types::AgentDefinition>,

    /// Base directory single-run (non-chain, non-parallel) output artifacts are written under,
    /// when no more specific output path is resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub single_run_output_base_dir: Option<PathBuf>,
    /// The effective recursion-depth ceiling new top-level runs start from (R-SA-055/056's
    /// tightening-only algorithm may only lower this per nested spawn, never raise it). Default 2
    /// (func-SA §4.7).
    pub max_subagent_depth: u32,
    /// Base directory new git worktrees (R-SA-060..064's `worktree: true` fan-out isolation) are
    /// created under. `None` defers to a per-repository computed default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_base_dir: Option<PathBuf>,
    /// An optional external setup script invoked once per `worktree: true` group after worktree
    /// creation, before any child process is spawned into it (R-SA-063). Matches pi's
    /// `ExtensionConfig.worktreeSetupHook?: string` (shared/types.ts:876): a bare **script-path string**
    /// (e.g. `"./scripts/setup-worktree.mjs"`), NOT a `{ command, args }` object — pi resolves it
    /// into a runnable `{ hookPath, timeoutMs }` at spawn time (`subagent-runner.ts:1975`). The
    /// crate-internal runnable shape (`spawn::worktree`'s `WorktreeSetupHookConfig`/[`HookSpec`]) is
    /// derived from this path plus [`Self::worktree_setup_hook_timeout_ms`] downstream, not stored
    /// here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_setup_hook: Option<PathBuf>,
    /// Timeout, in milliseconds, for the worktree setup hook (R-SA-063: "target 30000ms, if
    /// unset"). `None` here means "use the hard-coded 30000ms default" — the concrete default
    /// constant itself lives in `spawn::worktree::DEFAULT_WORKTREE_SETUP_HOOK_TIMEOUT_MS`, not
    /// duplicated here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_setup_hook_timeout_ms: Option<u64>,
    /// pi `ExtensionConfig.fleetView?: boolean` (`shared/types.ts:1750-1751`, its own comment:
    /// "Show the Claude Code-style navigable fleet. Defaults to true."). Read by upstream as
    /// `config.fleetView !== false` (`extension/index.ts:333`), so ONLY an explicit `false`
    /// disables it — which is exactly what a `bool` defaulting to `true` expresses here.
    /// Consumed by `extension.rs`'s `refresh_fleet_status_widget`, which publishes nothing when it
    /// is off (upstream's `fleetStatus` is `undefined` in that case, `extension/index.ts:378-383`).
    pub fleet_view: bool,
    /// pi `ExtensionConfig.fleetViewPlacement?: FleetViewPlacement` (`shared/types.ts:1752-1753`,
    /// its own comment: "Place the persistent FleetView above or below the editor. Defaults to
    /// belowEditor."). Resolved through
    /// [`crate::tui::fleet_status::resolve_fleet_view_placement`] — upstream's own
    /// `resolveFleetViewPlacement(config.fleetViewPlacement)` (`extension/index.ts:334`) — which
    /// accepts ONLY the exact string `"aboveEditor"` and treats everything else as below.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fleet_view_placement: Option<String>,
    /// The `wait` tool's config gate — pi `ExtensionConfig.waitTool?: WaitToolConfig`
    /// (`extension/index.ts:332` `resolveWaitToolConfig(config.waitTool)`), accepting either a bare
    /// boolean or `{ enabled?: boolean }`. `None` (the field omitted) = enabled, pi's default.
    /// [`crate::background::wait::WAIT_TOOL_ENABLED_ENV`] overrides whatever this says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_tool: Option<crate::background::wait::WaitToolSetting>,
    /// The durable-mission store config — pi `ExtensionConfig.missions?: MissionStoreConfig`
    /// (`pi-subagents/src/missions/types.ts:102-108`, validated on every config read by
    /// `extension/config.ts:25`'s `validateMissionStoreConfig`).
    ///
    /// `None` (the field omitted) is the default and means "missions enabled, default directories,
    /// global pointer index on": every field inside is itself optional and
    /// [`crate::missions::resolve_mission_store_location`] supplies the defaults. Setting
    /// `{"enabled": false}` disables only the AUTOMATIC per-launch mission creation — an explicit
    /// `mission`/`missionId` parameter and the six `mission.*` actions still work
    /// (`missions/lifecycle.ts:65-66`).
    ///
    /// Validated through [`crate::missions::validate_mission_store_config`] by
    /// [`Self::validate_missions`], which the config loader calls: serde alone would silently
    /// accept an unknown key inside the block, and upstream refuses one loudly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missions: Option<crate::missions::MissionStoreConfig>,
    /// SUBA-016 — pi `ExtensionConfig.scheduledRuns?: ScheduledRunsConfig`
    /// (`shared/types.ts:2501-2506`, field `:2651` @v0.68.0): durable schedules.
    ///
    /// `None` (the key omitted) ENABLES scheduled runs with every default — see
    /// [`Self::scheduled_runs_enabled`] for why that is upstream's polarity and not an oversight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_runs: Option<ScheduledRunsConfig>,
    /// SUBA-152 — pi `ExtensionConfig.disabledFeatures?: SubagentFeature[]`
    /// (`shared/types.ts:2679` @v0.75.0): the feature groups an operator removes from the
    /// parent-facing `subagent` tool.
    ///
    /// Typed on the closed [`crate::disabled_features::SubagentFeature`] enum rather than
    /// `Vec<String>`, so a name that reaches this field was checked twice — once by
    /// [`Self::validate_disabled_features`] on the raw JSON, with upstream's own sentence, and
    /// once by serde. The raw validator runs FIRST (it is in [`Self::validate_raw_config`], which
    /// the loader calls before the typed parse), which is why a typed field is safe here where
    /// [`Self::checkpoint_before_deadline_ms`] had to be held raw: by the time serde sees this
    /// array every entry is already known to be one of the 15 names.
    ///
    /// Sits beside [`Self::scheduled_runs`] because the two resolve ONE surface together —
    /// [`Self::disabled_feature_surface`] folds `scheduledRuns.enabled: false` in as the
    /// synthetic sixteenth group `schedules`, and `disabledFeatures` deliberately refuses that
    /// name so there is exactly one way to turn schedules off.
    ///
    /// `disabledFeatures` is also one of [`FAIL_CLOSED_CONFIG_KEYS`] (upstream
    /// `extension/config.ts:17`), where it was listed deliberately ahead of this port: a
    /// `config.json` that declares it and fails validation is refused outright rather than
    /// replaced by the built-in defaults.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disabled_features: Option<Vec<crate::disabled_features::SubagentFeature>>,
    /// SUBA-059 — pi `ExtensionConfig.artifactConfig?: Pick<ArtifactConfig, "cleanupDays">`
    /// (`shared/types.ts:1859` @v0.47.1, *"Artifact cleanup retention. Set cleanupDays to 0 to
    /// disable cleanup."*), read at `extension/index.ts:369-370` as
    /// `config.artifactConfig?.cleanupDays ?? DEFAULT_ARTIFACT_CONFIG.cleanupDays` and handed
    /// straight to `cleanupAllArtifactDirs`. Landed in `b69aafb` ("fix: honor artifact cleanup
    /// retention config", #1013), released v0.47.1.
    ///
    /// Note the upstream TYPE: it is a `Pick` of ONE field, not the whole `ArtifactConfig`. The
    /// per-run `enabled`/`include*` switches are not configurable through `config.json` upstream,
    /// so advertising them here would recreate the accepted-and-ignored defect this item exists to
    /// close. [`ArtifactRetentionConfig`] mirrors the `Pick` exactly.
    ///
    /// `None` (the key omitted) means pi's `DEFAULT_ARTIFACT_CONFIG.cleanupDays` = 7.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_config: Option<ArtifactRetentionConfig>,
    /// SUBA-048 — pi `ExtensionConfig.artifactDir?: ArtifactDirPreference`
    /// (`shared/types.ts:1857` @v0.47.1: *"Where to store subagent artifact files. Defaults to
    /// 'project' (cwd/.pi/subagents). Set to 'session' for pi session dir, or 'temp' for OS
    /// temp."*), seeded onto the live state at `extension/index.ts:375` and consulted by
    /// `getArtifactsDir`/`getChainRunsDir`.
    ///
    /// `None` (the key omitted) is pi's `project` default. An INVALID value must be refused at
    /// config load — see [`Self::validate_artifact_dir`], which is upstream's own `throw`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_dir: Option<crate::artifacts::ArtifactDirPreference>,
    /// SUBA-139/SUBA-153 — pi `ExtensionConfig.toolActivation?: ToolActivationMode`
    /// (`shared/types.ts:2686-2687` @v0.76.1: *"How a new parent session offers the subagent tool.
    /// Defaults to auto."*), handed to `registerSubagentToolActivation` at
    /// `extension/index.ts:1193-1199`. See [`crate::extension::tool_activation`].
    ///
    /// `None` (the key omitted) is pi's `options.mode ?? "auto"`. A typed enum is safe for the
    /// [`Self::disabled_features`] reason: [`Self::validate_tool_activation`] runs on the raw JSON
    /// first, with upstream's own sentence, and `toolActivation` is one of
    /// [`FAIL_CLOSED_CONFIG_KEYS`], so an invalid value refuses the file before serde sees it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_activation: Option<ToolActivationMode>,
    /// SUBA-064 — pi `ExtensionConfig.authorityPolicy?: AuthorityPolicyConfig`, consulted by
    /// `resolveAuthorityDecision` (`policy/authority.ts:23`) and — the live-reachable half — by the
    /// `stop`/`steer` gate at `runs/foreground/subagent-executor.ts:4412-4423` @v0.43.0.
    ///
    /// `None` (the key omitted) means every action takes its
    /// [`authority::AuthorityAction::default_decision`]. An INVALID block must fail config load —
    /// see [`Self::validate_authority_policy`], which is upstream's own `throw`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authority_policy: Option<authority::AuthorityPolicyConfig>,
    /// SUBA-008 — pi `ExtensionConfig.turnBudget?: TurnBudgetConfig` (`shared/types.ts:1766`
    /// @v0.43.0), the LAST rung of the assistant-turn-budget chain
    /// (`effectiveParams.turnBudget ?? deps.config.turnBudget`,
    /// `runs/foreground/subagent-executor.ts:4928`), where `effectiveParams.turnBudget` has already
    /// absorbed the agent's own `turnBudget:` frontmatter.
    ///
    /// Carried RAW rather than pre-resolved because upstream validates it at USE time, through the
    /// same `resolveTurnBudgetConfig` call that validates the tool param — so a malformed
    /// `subagents.turnBudget` produces the tool call's own error text with upstream's label, and
    /// does not take the whole extension down at load. `None` (the key omitted) is unbudgeted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_budget: Option<serde_json::Value>,
    /// SUBA-077 — pi `config.timeoutMs`, read through `resolveConfigDefaultTimeoutMs`
    /// (`runs/foreground/subagent-executor.ts:2684` @v0.57.0): the global default wall-clock
    /// deadline, replacing the built-in backstop wherever a concrete default is applied. It is the
    /// only way to raise a long fan-out's ceiling without passing `timeoutMs` on every call.
    ///
    /// Carried RAW, exactly like [`Self::turn_budget`] and for the SAME reason — with one
    /// difference worth stating: upstream's validator returns `undefined` for ANY invalid value and
    /// never errors, so a malformed `subagents.timeoutMs` must degrade to the built-in default
    /// rather than fail a run. A typed `Option<u64>` here would be worse still: it would fail
    /// deserialization of this WHOLE struct on `"timeoutMs": -5` and take every other setting down
    /// with it. Validated at use by `extension::tool::params::resolve_config_default_timeout_ms`
    /// — named rather than linked, because `extension::tool` is a private module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<serde_json::Value>,
    /// CFG-067 — pi `ExtensionConfig.toolTimeoutMs` (`shared/types.ts:2686-2689`, advertised at
    /// `extension/schemas.ts:364`): the global PER-TOOL-CALL deadline, the third rung of
    /// `resolveToolTimeoutMs` under an explicit call-site `toolTimeoutMs` and each agent's own
    /// `toolTimeoutMs:` frontmatter, and above
    /// [`crate::exec::tool_timeout::TOOL_TIMEOUT_ENV`].
    ///
    /// Carried RAW for the same reason [`Self::timeout_ms`] is — `"toolTimeoutMs": -5` must not fail
    /// this whole struct's deserialization and take every other setting with it — but the validated
    /// outcome differs, and the difference is upstream's: `resolveToolTimeoutMs` REFUSES an invalid
    /// value with a message (`tool-timeout.ts:82`) where `resolveConfigDefaultTimeoutMs` silently
    /// ignores one. A run whose only `toolTimeoutMs` is a malformed global therefore fails to start,
    /// which is what upstream does (`execution.ts:1675-1685`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_timeout_ms: Option<serde_json::Value>,
    /// SUBA-079 — pi `config.defaultSubagentContext` (`extension/config.ts:140-142` @v0.57.0): the
    /// global fork/fresh preference for every subagent launch that does not name one explicitly.
    ///
    /// **It OUTRANKS each agent's own `defaultContext`**, unlike every other settings rung here —
    /// `"fresh"` exists precisely to overrule agents that declare `defaultContext: fork`. See
    /// [`crate::fork_context::resolve_effective_context`] for the full ladder.
    ///
    /// Carried RAW like [`Self::turn_budget`], and validated at use by
    /// `fork_context::resolve_default_subagent_context`. Unlike [`Self::timeout_ms`], upstream
    /// THROWS for an invalid value rather than ignoring it, so validation here is loud — but doing
    /// it at USE keeps a malformed value from failing this whole struct's deserialization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_subagent_context: Option<serde_json::Value>,
    /// SUBA-025 — pi `ExtensionConfig.toolDescriptionMode?: ToolDescriptionMode`, read at
    /// `extension/index.ts:458` (@v0.34.0) / `:540` (@v0.43.0) as
    /// `description: buildSubagentToolDescription(config)`.
    ///
    /// Carried RAW, exactly like [`Self::turn_budget`] and for the SAME upstream reason: pi's
    /// `resolveToolDescriptionMode` (`tool-description.ts:104`) does not throw on a bad value — it
    /// `console.warn`s and degrades to `"full"`. A parsed enum here would either reject the whole
    /// `config.json` at load (which upstream does not) or silently drop the key without the
    /// warning (which is the accepted-and-ignored defect this item exists to close).
    ///
    /// `None` (the key omitted) is pi's `"full"` default. Resolved through
    /// [`tool_description::build_subagent_tool_description`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_description_mode: Option<serde_json::Value>,
    /// VL-S11 R3 — pi `ExtensionConfig.foregroundDetachShortcut?: string`
    /// (`shared/types.ts:2603` @v0.68.0, its own comment: *"Optional shortcut that detaches the
    /// active foreground single-subagent run."*), threaded to `registerSlashCommands` at
    /// `extension/index.ts:856` and consumed by `if (options.foregroundDetachShortcut)
    /// pi.registerShortcut(…)` (`slash/slash-commands.ts:1007-1012`).
    ///
    /// **Opt-in, exactly as upstream.** `None` (the key omitted) registers NO chord at all — that
    /// truthiness test around the whole `registerShortcut` call is upstream's entire default, and
    /// `/subagents-detach` remains reachable as a command either way. The empty string is the same
    /// falsy value and means the same thing; it is also how a user turns the chord back OFF at this
    /// tier after setting it, without falling through to
    /// `crate::extension::host::shortcuts::FOREGROUND_DETACH_SHORTCUT_ENV`.
    ///
    /// **This tier OUTRANKS that env var**, which is the `[CYRUP-DELTA]` lower rung and the crate's
    /// only pre-existing home for the key. The order is upstream's own: the chord IS a settings
    /// key there (validated at `extension/config.ts:152-155` as *"config.foregroundDetachShortcut
    /// must be a valid keybinding string such as \"ctrl+b\""*), and the env var is cyrup's
    /// addition for a caller that cannot edit `config.json`. A configured setting must therefore be
    /// what a machine-wide exported variable cannot silently override. Resolved by
    /// [`crate::extension::SubagentsExtension::foreground_detach_shortcut`], which is where
    /// both rungs and the trimming live.
    ///
    /// Carried as a plain `Option<String>` rather than validated here: the resolver trims and
    /// treats blank as falsy, and an unparseable chord is refused by the host's own shortcut
    /// resolution (`cyrup_ext::ExtensionRegistry::resolve_shortcuts`) with a diagnostic, rather
    /// than taking the whole `config.json` down at load the way upstream's `throw` does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_detach_shortcut: Option<String>,
    /// pi `completionBatch` (`shared/types.ts:2663`, interface `:351-365` @v0.68.0) — the lead-in
    /// debounce that coalesces a burst of background completions into one grouped notice.
    /// SUBA-017; resolved by `resolve_completion_batch_config`.
    ///
    /// Held as the RAW JSON value rather than a typed field, deliberately: `SubagentExtensionConfig`
    /// is deserialized in one shot, so a strict type would let one malformed value in a user's
    /// config fail the ENTIRE parse. Keeping it raw lets the owning feature resolve it with
    /// upstream's own per-key diagnostic while every other key still loads.
    pub completion_batch: Option<serde_json::Value>,
    /// pi `asyncWidget` — whether the async-jobs widget is shown. SUBA-061.
    ///
    /// Held as the RAW JSON value rather than a typed field, deliberately: `SubagentExtensionConfig`
    /// is deserialized in one shot, so a strict type would let one malformed value in a user's
    /// config fail the ENTIRE parse. Keeping it raw lets the owning feature resolve it with
    /// upstream's own per-key diagnostic while every other key still loads.
    pub async_widget: Option<serde_json::Value>,
    /// SUBA-162 — pi `asyncWidgetCollapsed` (`shared/types.ts:2693`, validated
    /// `extension/config.ts:187-188` @ad11b7ab, `53aee6d8`/#2621): start the async-jobs widget as
    /// its one-line card. Resolved by [`Self::async_widget_collapsed`].
    ///
    /// Held RAW for [`Self::async_widget`]'s reason; [`Self::validate_async_widget_collapsed`]
    /// refuses a non-boolean with upstream's sentence.
    pub async_widget_collapsed: Option<serde_json::Value>,
    /// SUBA-162 — pi `asyncWidgetLayout` (`shared/types.ts:2695`, validated
    /// `extension/config.ts:190-191` @ad11b7ab, `588d2cfd`/#2738): `"adaptive"` (default) or
    /// `"rows"`. Resolved by [`Self::async_widget_layout`].
    ///
    /// Held RAW for [`Self::async_widget`]'s reason; [`Self::validate_async_widget_layout`]
    /// refuses anything else with upstream's sentence.
    pub async_widget_layout: Option<serde_json::Value>,
    /// pi `inlineToolDisplay` — how a finished subagent result renders inline. SUBA-061.
    ///
    /// Held as the RAW JSON value rather than a typed field, deliberately: `SubagentExtensionConfig`
    /// is deserialized in one shot, so a strict type would let one malformed value in a user's
    /// config fail the ENTIRE parse. Keeping it raw lets the owning feature resolve it with
    /// upstream's own per-key diagnostic while every other key still loads.
    pub inline_tool_display: Option<serde_json::Value>,
    /// pi `fleetKeybindings` — per-action replacement bindings for the full fleet inspector
    /// (`resolveFleetKeybindings`). SUBA-061.
    ///
    /// Held as the RAW JSON value rather than a typed field, deliberately: `SubagentExtensionConfig`
    /// is deserialized in one shot, so a strict type would let one malformed value in a user's
    /// config fail the ENTIRE parse. Keeping it raw lets the owning feature resolve it with
    /// upstream's own per-key diagnostic while every other key still loads.
    pub fleet_keybindings: Option<serde_json::Value>,
    /// SUBA-073 — pi `ExtensionConfig.permissions?: PermissionConfig` (`shared/types.ts:2268`
    /// @v0.57.0, *"Opt-in native tool permissions. Bash remains outside this policy."*). Carried
    /// RAW, exactly like [`Self::turn_budget`] and for the same reason: validated at the point of
    /// use ([`crate::exec::permissions::validate_permission_config`]) rather than at config load,
    /// so a malformed block degrades that one resolution rather than discarding the whole config
    /// file.
    ///
    /// `None` (the key omitted) means no global policy rung — the effective policy is then
    /// whatever the agent's own frontmatter declares, or no policy at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<serde_json::Value>,
    /// SUBA-119 — pi `ExtensionConfig.modelResponseAliases?: Record<string, string[]>`, read at
    /// `subagent-executor.ts:1367`/`:1749`/`:2008`/`:3355`/`:4029` and handed to every run as
    /// `options.modelResponseAliases`.
    ///
    /// Operator-declared mappings from a launch candidate's BASE `provider/model` id to the raw
    /// response ids that legitimately identify it. This is the ONLY escape from
    /// [`crate::exec::model_verification::format_subagent_model_verification_error`]'s hard run
    /// failure, which is why it is a config key and not a run param: a router that substitutes a
    /// model has to be declared once, not argued about per call.
    ///
    /// Validated at config load by [`Self::validate_model_response_aliases`] — upstream's
    /// `validateModelResponseAliases(config.modelResponseAliases)` (`extension/config.ts:176`) —
    /// so a malformed map is refused rather than dropped, because a dropped map means the run the
    /// operator was trying to unblock keeps failing with the same error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_response_aliases: Option<crate::exec::model_verification::ModelResponseAliases>,
    /// SUBA-128 — pi `ExtensionConfig.checkpointBeforeDeadlineMs?: number` (`shared/types.ts:2695`
    /// @v0.71.0, resolved at `subagent-executor.ts:3460` as `params.checkpointBeforeDeadlineMs ??
    /// config.checkpointBeforeDeadlineMs`): the global default for the async single-agent launch
    /// option of the same name — how long before its deadline the runner asks the child to finish
    /// the current tool call and hand off.
    ///
    /// Carried RAW like [`Self::default_subagent_context`] and for the same reason: upstream
    /// THROWS on a bad value ([`Self::validate_checkpoint_before_deadline_ms`], run by
    /// [`Self::validate_raw_config`]), and a typed field would instead fail this whole struct's
    /// deserialization. Read through [`Self::checkpoint_before_deadline_ms`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_before_deadline_ms: Option<serde_json::Value>,
    /// SUBA-178 — pi `ExtensionConfig.runnerLaunchers?: Record<string, string[]>`
    /// (`shared/types.ts:2700-2701` @ad11b7ab): "Named argv prefixes for background runners;
    /// agents select one with `launcher: <name>`. User config only."
    ///
    /// User config only holds here because the loader (`crates/cyrup/src/subagent_config.rs`)
    /// reads this struct from the user agent dir alone; no settings or override tier carries the
    /// key. Validated at load by [`Self::validate_runner_launchers`] and one of
    /// [`FAIL_CLOSED_CONFIG_KEYS`], so a malformed map refuses the whole file rather than being
    /// dropped, which would turn every agent that names a launcher into a launch failure with no
    /// clue why (and, before SUBA-178, into an unwrapped run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_launchers: Option<crate::runner_launcher::RunnerLaunchers>,
}

/// The `config.json` keys pi declares on `ExtensionConfig` at v0.68.0 (`shared/types.ts:2596-2690`)
/// that this port has no reader for, each with what it would drive. Reported by
/// [`SubagentExtensionConfig::config_warnings`] when set, rather than dropped by serde.
///
/// Each is a real feature gap, not a decision that it is out of scope; the ledger carries them.
pub const UNPORTED_CONFIG_KEYS: [(&str, &str); 10] = [
    ("forkContext", "pruned fork-context preparation"),
    ("mainWindowRenderer", "main-chat renderer density controls"),
    ("orcaProgressTabs", "Orca observer tabs"),
    ("toolBudget", "a config-level tool-budget default"),
    ("usageBudget", "a config-level usage-budget default"),
    ("worktree", "a config-level managed-worktree default"),
    ("worktreeProvider", "worktree allocator selection"),
    (
        "worktreeBranchPrefix",
        "managed worktree branch namespacing",
    ),
    ("intercomBridge", "intercom bridge configuration"),
    ("resultScanLogging", "result-index scan logging"),
];

/// SUBA-153 — pi `ToolActivationMode` (`shared/types.ts:2608` @v0.76.1): how a new parent session
/// offers the `subagent` tool. The wire spelling is upstream's lowercase string.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolActivationMode {
    /// pi `"auto"`, the default: a fresh session starts with the `subagents_enable` loader only
    /// when enabling `subagent` mid-conversation is cache-safe for its model; otherwise
    /// `subagent` is active from the start and no loader is offered.
    #[default]
    Auto,
    /// pi `"dynamic"`: every session is offered the loader, whatever the model.
    Dynamic,
    /// pi `"eager"`: no loader is registered, so `subagent` is active from the first request.
    Eager,
}

/// SUBA-166 — pi `FAIL_CLOSED_CONFIG_KEYS` (`extension/config.ts:17` @v0.75.0): the `config.json`
/// keys whose mere PRESENCE turns a validation failure from "warn and use the built-in defaults"
/// into a refusal of the whole file. Upstream's own comment: explicit route identity, worktree,
/// checkpoint and tool-surface policies "must not be silently discarded and replaced by the
/// built-in defaults after validation fails".
///
/// `9f1c2552` (#2624) widened the list from eight keys to eleven by adding `authorityPolicy`,
/// `permissions` and `toolBudget`, for the failure its changelog names: an invalid value for ANY
/// key "silently drops `authorityPolicy`, `permissions`, or `toolBudget`". SUBA-178: `e4b52b4b`
/// (#2720) appended `runnerLaunchers` as the twelfth (`config.ts:17` @ad11b7ab), since a dropped
/// launcher map would leave every agent that names a launcher unable to launch.
///
/// A closed set that lives with the schema, not with the loader — the keys are a property of what
/// `config.json` may declare, and some of them were listed before this port had a field for them
/// ([`UNPORTED_CONFIG_KEYS`]'s `toolBudget` still has none; `disabledFeatures` landed with
/// SUBA-152 and `toolActivation` with SUBA-153): a key nothing reads yet still means the operator
/// was declaring a policy, so the list is complete BEFORE those keys are ported and does not have
/// to be revisited when they are.
///
/// Order is upstream's, so [`SubagentExtensionConfig::invalid_config_disposition`] reports the keys
/// in the order pi declares them.
pub const FAIL_CLOSED_CONFIG_KEYS: [&str; 12] = [
    "worktreeProvider",
    "worktreeBranchPrefix",
    "modelResponseAliases",
    "modelExclusions",
    "checkpointBeforeDeadlineMs",
    "disabledFeatures",
    "scheduledRuns",
    "toolActivation",
    "authorityPolicy",
    "permissions",
    "toolBudget",
    "runnerLaunchers",
];

/// SUBA-166 — what a `config.json` that EXISTS but failed validation must do, as a named outcome
/// rather than an empty-vector convention: pi's `loadConfig` (`extension/config.ts:226-240`
/// @v0.75.0) catches the validation failure, re-reads the file, and rethrows when the object holds
/// any [`FAIL_CLOSED_CONFIG_KEYS`] key — only a file with none of them falls back to `{}` with a
/// logged error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvalidConfigDisposition {
    /// No fail-closed key is set: report the failure and fall back to the built-in defaults, as
    /// this port's loader has always done (pi's `console.error` + `return {}`).
    DefaultWithWarning,
    /// At least one fail-closed key is set, so the file must be refused outright rather than
    /// replaced by the defaults. Carries the keys that forced it, in [`FAIL_CLOSED_CONFIG_KEYS`]
    /// order, so the refusal can name what the operator would otherwise have lost.
    Refuse(Vec<&'static str>),
}

/// SUBA-128 — the largest `checkpointBeforeDeadlineMs` upstream accepts, as a config value
/// (`extension/config.ts:149`) and as a tool parameter (`extension/schemas.ts:363`).
pub const MAX_CHECKPOINT_BEFORE_DEADLINE_MS: u64 = 2_147_483_647;

/// A JSON value that is a positive integer no larger than [`MAX_CHECKPOINT_BEFORE_DEADLINE_MS`]
/// (JS `Number.isInteger(v) && v > 0 && v <= 2147483647`).
fn checkpoint_before_deadline_ms_value(value: &serde_json::Value) -> Option<u64> {
    let number = value.as_f64()?;
    (number.fract() == 0.0 && number > 0.0 && number <= MAX_CHECKPOINT_BEFORE_DEADLINE_MS as f64)
        .then_some(number as u64)
}

/// SUBA-059 — pi's `Pick<ArtifactConfig, "cleanupDays">` (`shared/types.ts:1859` @v0.47.1): the
/// only artifact field `config.json` may set. A separate type from
/// [`crate::artifacts::ArtifactConfig`] precisely because that struct carries five more fields that
/// upstream does NOT read from config.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactRetentionConfig {
    /// Delete artifacts older than this many days on every extension load. `0` DISABLES the sweep
    /// (`shared/types.ts:1858`), which is why [`crate::artifacts::cleanup_old_artifacts`] carries an
    /// explicit `<= 0` short-circuit (`shared/artifacts.ts:231`) — a literal `0` under the
    /// `now - days * ONE_DAY` arithmetic would otherwise mean "delete everything".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_days: Option<u64>,
}

/// pi's hardcoded default for `parallel.maxTasks` (func-SA §4.7) — the cap applied when the nested
/// `parallel` object, or its `maxTasks` field, is omitted from `config.json`.
pub const DEFAULT_PARALLEL_MAX_TASKS: u32 = 8;
/// pi's hardcoded default for `parallel.concurrency` (func-SA §4.7).
pub const DEFAULT_PARALLEL_CONCURRENCY: u32 = 4;

impl Default for SubagentExtensionConfig {
    /// Tier 5 of R-SA-133: the hardcoded extension defaults every other tier layers on top of.
    fn default() -> Self {
        Self {
            // CFG-067 — no global per-tool deadline unless `config.json` states one; the fast-tool
            // defaults still apply per call (`tool_timeout::effective_tool_timeout_ms`).
            tool_timeout_ms: None,
            // pi `resolveAsyncByDefault` (`config.ts:222-224`): `config.asyncByDefault !== false`
            // — an ABSENT key means TRUE, so a stock install with no `config.json` backgrounds.
            // A plain `bool` seeded `true` reproduces that tri-state exactly: absent -> this
            // default, `false` -> false, `true` -> true. Upstream publishes the opt-out in its own
            // module header (`index.ts:9`) and in the `async` param description (`schemas.ts:324`);
            // seeding this `false` made that documented opt-out a no-op, because the port already
            // behaved as if it had been set.
            async_by_default: true,
            force_top_level_async: false,
            global_concurrency_limit: 20,
            max_subagent_spawns_per_session: 40,
            // Absent, not `Some(64)`: the default belongs to the resolver's last rung, so a
            // config that never mentions the key cannot be told apart from one that pins 64 here.
            max_subagent_spawns_per_run: None,
            parallel: None,
            control: None,
            chain: None,
            model_exclusions: None,
            // Absent, not `Some(0)`: `0` and absent both resolve to "unlimited", but only absent
            // says the operator never expressed an opinion — and an absent key is what keeps
            // `acquire` from touching the filesystem at all on a stock install.
            max_active_async_runs_per_session: None,
            capacity: None,
            proactive_skill_subagents: None,
            default_session_dir: None,
            spawn_command: None,
            roots: crate::paths::Roots::from_env(),
            env_overrides: std::collections::BTreeMap::new(),
            child_env: std::collections::BTreeMap::new(),
            client_agents: Vec::new(),
            single_run_output_base_dir: None,
            max_subagent_depth: 2,
            worktree_base_dir: None,
            worktree_setup_hook: None,
            worktree_setup_hook_timeout_ms: None,
            // pi `config.fleetView !== false` (`extension/index.ts:333`) — on unless explicitly off.
            fleet_view: true,
            fleet_view_placement: None,
            wait_tool: None,
            missions: None,
            scheduled_runs: None,
            // SUBA-152 — pi's own default is an absent key, i.e. nothing disabled and the full
            // tool advertised. `Some(vec![])` would mean the same thing but would also round-trip
            // an empty array back into a written `config.json`.
            disabled_features: None,
            artifact_config: None,
            artifact_dir: None,
            // SUBA-153 — pi `options.mode ?? "auto"` (`tool-activation.ts:85`).
            tool_activation: None,
            authority_policy: None,
            turn_budget: None,
            timeout_ms: None,
            default_subagent_context: None,
            // SUBA-025 — pi's `mode === undefined => "full"` (`tool-description.ts:106`).
            tool_description_mode: None,
            permissions: None,
            // SUBA-119 — no operator-declared response-id aliases, which is every installation
            // that has not been served a substituted model.
            model_response_aliases: None,
            // SUBA-128 — upstream has no built-in default: absent means no checkpoint request.
            checkpoint_before_deadline_ms: None,
            // SUBA-178 — no launchers unless the user config declares them.
            runner_launchers: None,
            // VL-S11 R3 — upstream's own default: `if (options.foregroundDetachShortcut)`
            // (`slash-commands.ts:1007`) registers NOTHING with the key absent. Opt-in, and
            // deliberately so; see the field's doc for why a default-on chord was rejected.
            foreground_detach_shortcut: None,
            completion_batch: None,
            async_widget: None,
            async_widget_collapsed: None,
            async_widget_layout: None,
            inline_tool_display: None,
            fleet_keybindings: None,
        }
    }
}

impl SubagentExtensionConfig {
    /// SUBA-064 — pi `validateAuthorityPolicy(config.authorityPolicy)`
    /// (`policy/authority.ts:30-45`), applied to the RAW config JSON beside
    /// [`Self::validate_missions`] for the same reason: serde drops an unknown action key and a bad
    /// decision string silently, where upstream throws.
    ///
    /// # Errors
    ///
    /// Upstream's typed refusals — see [`authority::validate_authority_policy`].
    pub fn validate_authority_policy(raw: &serde_json::Value) -> Result<(), String> {
        authority::validate_authority_policy(raw.get("authorityPolicy"), "config.authorityPolicy")
    }

    /// SUBA-152 — pi `validateDisabledFeatures(config.disabledFeatures)`
    /// (`extension/config.ts:185` @v0.75.0), applied to the RAW config JSON beside
    /// [`Self::validate_missions`] and for the same reason: serde's own rejection names no key and
    /// cannot tell the four cases apart, where upstream has a distinct sentence for each.
    ///
    /// # Errors
    ///
    /// Upstream's four sentences — see
    /// [`crate::disabled_features::validate_disabled_features`].
    pub fn validate_disabled_features(raw: &serde_json::Value) -> Result<(), String> {
        crate::disabled_features::validate_disabled_features(raw)
    }

    /// SUBA-152 — pi `resolveDisabledFeatureSurface(config)`
    /// (`shared/disabled-features.ts:82`, called at `extension/index.ts:707`,
    /// `extension/fanout-child.ts:216` and `runs/foreground/subagent-executor.ts:5286`): the
    /// `{features, params, actions}` surface every gate and the operator notice read.
    ///
    /// This is the ONE production call site of
    /// [`crate::disabled_features::resolve_disabled_feature_surface`], which takes the
    /// scheduled-runs switch as an already-resolved `bool` precisely so the tri-state polarity
    /// lives in exactly one place: [`Self::scheduled_runs_enabled`]. Re-deriving
    /// `enabled == Some(false)` at the call below would reproduce the inversion that accessor's
    /// own doc warns about, and would silently strip the nine `schedule.*` verbs from every
    /// default config.
    #[must_use]
    pub fn disabled_feature_surface(&self) -> crate::disabled_features::DisabledFeatureSurface {
        crate::disabled_features::resolve_disabled_feature_surface(
            self.disabled_features.as_deref().unwrap_or_default(),
            self.scheduled_runs_enabled(),
        )
    }

    /// SUBA-016 — pi `scheduledRunsEnabled` (`runs/background/scheduled-runs.ts:96`):
    /// `config.scheduledRuns?.enabled !== false`.
    ///
    /// Read through this accessor, NEVER inline. The polarity is a TRI-STATE and it is the
    /// opposite of the obvious one: absent and `true` both ENABLE, and only the literal `false`
    /// disables. That is why [`ScheduledRunsConfig::enabled`] is an `Option<bool>` rather than the
    /// plain `bool` [`Self::async_by_default`] uses - a plain `bool` with `#[serde(default)]`
    /// would disable scheduled runs by default for every existing config on disk, silently.
    #[must_use]
    pub fn scheduled_runs_enabled(&self) -> bool {
        self.scheduled_runs
            .as_ref()
            .and_then(|config| config.enabled)
            != Some(false)
    }

    /// SUBA-016 - pi `resolveMaxPending` (`scheduled-runs.ts:387-390`): an integer `>= 1`, else
    /// [`crate::background::scheduled_runs::DEFAULT_MAX_PENDING`].
    #[must_use]
    pub fn scheduled_runs_max_pending(&self) -> u32 {
        self.scheduled_runs
            .as_ref()
            .and_then(|config| config.max_pending)
            .filter(|value| *value >= 1)
            .unwrap_or(crate::background::scheduled_runs::DEFAULT_MAX_PENDING)
    }

    /// SUBA-016 - pi `deps.storeRoot` (`scheduled-runs.ts:100`), the third parameter of
    /// `scheduledRunStorePath`.
    ///
    /// Configuring one also flips `ScheduleStore::project_cwd` to `None` (pi `:960`), which
    /// DISABLES `assertScheduleRoot`'s containment checks - the root is then a sandbox the
    /// operator chose, and there is no project to contain it within. That coupling is recorded
    /// here, at the key that causes it, because the store itself cannot see the config.
    #[must_use]
    pub fn scheduled_runs_store_root(&self) -> Option<std::path::PathBuf> {
        self.scheduled_runs
            .as_ref()
            .and_then(|config| config.store_root.clone())
    }

    /// SUBA-048 — the artifact-directory preference this process resolves runs against: pi
    /// `config.artifactDir ?? DEFAULT_ARTIFACT_CONFIG.dir` (`extension/index.ts:375` @v0.47.1).
    #[must_use]
    pub fn artifact_dir_preference(&self) -> crate::artifacts::ArtifactDirPreference {
        self.artifact_dir.unwrap_or_default()
    }

    /// SUBA-048 — pi `validateConfig`'s first clause (`extension/config.ts:51-53` @v0.47.1):
    /// `if (config.artifactDir !== undefined && !ARTIFACT_DIR_PREFERENCES.has(config.artifactDir))
    /// throw ...`. Applied to the RAW config JSON because serde silently drops an unknown enum
    /// string where upstream THROWS — the same reason [`Self::validate_missions`] exists.
    ///
    /// # Errors
    ///
    /// `config.artifactDir must be "project", "session", or "temp"`.
    pub fn validate_artifact_dir(raw: &serde_json::Value) -> Result<(), String> {
        let Some(value) = raw.get("artifactDir") else {
            return Ok(());
        };
        let invalid = r#"config.artifactDir must be "project", "session", or "temp""#.to_string();
        let Some(text) = value.as_str() else {
            return Err(invalid);
        };
        crate::artifacts::ArtifactDirPreference::parse(text).map(|_| ())
    }

    /// SUBA-162 — pi `validateConfig`'s `asyncWidgetCollapsed` clause (`extension/config.ts:187-188`
    /// @ad11b7ab): `if (config.asyncWidgetCollapsed !== undefined && typeof
    /// config.asyncWidgetCollapsed !== "boolean") throw ...`. An explicit `null` is refused too: it
    /// is not `undefined`.
    ///
    /// # Errors
    ///
    /// `config.asyncWidgetCollapsed must be a boolean`.
    pub fn validate_async_widget_collapsed(raw: &serde_json::Value) -> Result<(), String> {
        match raw.get("asyncWidgetCollapsed") {
            None | Some(serde_json::Value::Bool(_)) => Ok(()),
            Some(_) => Err("config.asyncWidgetCollapsed must be a boolean".to_string()),
        }
    }

    /// SUBA-162 — pi `validateConfig`'s `asyncWidgetLayout` clause (`extension/config.ts:190-191`
    /// @ad11b7ab): anything but `"adaptive"` or `"rows"` throws.
    ///
    /// # Errors
    ///
    /// `config.asyncWidgetLayout must be "adaptive" or "rows"`.
    pub fn validate_async_widget_layout(raw: &serde_json::Value) -> Result<(), String> {
        let Some(value) = raw.get("asyncWidgetLayout") else {
            return Ok(());
        };
        match value.as_str() {
            Some("adaptive" | "rows") => Ok(()),
            _ => Err(r#"config.asyncWidgetLayout must be "adaptive" or "rows""#.to_string()),
        }
    }

    /// SUBA-153 — pi `validateConfig`'s `toolActivation` clause (`extension/config.ts:178-180`
    /// @v0.76.1): `if (config.toolActivation !== undefined && config.toolActivation !== "auto" &&
    /// config.toolActivation !== "dynamic" && config.toolActivation !== "eager") throw ...`.
    /// Applied to the RAW config JSON for [`Self::validate_artifact_dir`]'s reason. An explicit
    /// `null` is refused too: it is not `undefined`.
    ///
    /// # Errors
    ///
    /// `config.toolActivation must be "auto", "dynamic", or "eager"`.
    pub fn validate_tool_activation(raw: &serde_json::Value) -> Result<(), String> {
        let Some(value) = raw.get("toolActivation") else {
            return Ok(());
        };
        match value.as_str() {
            Some("auto" | "dynamic" | "eager") => Ok(()),
            _ => Err(r#"config.toolActivation must be "auto", "dynamic", or "eager""#.to_string()),
        }
    }

    /// SUBA-059 — the retention horizon this load will sweep with: pi
    /// `config.artifactConfig?.cleanupDays ?? DEFAULT_ARTIFACT_CONFIG.cleanupDays`
    /// (`extension/index.ts:369` @v0.47.1).
    #[must_use]
    pub fn artifact_cleanup_days(&self) -> u64 {
        self.artifact_config
            .and_then(|c| c.cleanup_days)
            .unwrap_or(crate::artifacts::DEFAULT_CLEANUP_DAYS)
    }

    /// SUBA-059 — pi `validateArtifactConfig` (`extension/config.ts:40-47` @v0.47.1), applied to
    /// the RAW config JSON for the same reason [`Self::validate_missions`] is: serde alone accepts
    /// a wrong-typed `cleanupDays` and silently drops it, where upstream THROWS.
    ///
    /// Both messages are upstream's, verbatim.
    ///
    /// # Errors
    ///
    /// `config.artifactConfig must be a JSON object` for a non-object value, and
    /// `config.artifactConfig.cleanupDays must be a non-negative integer` for anything that is not
    /// a non-negative integer.
    pub fn validate_artifact_config(raw: &serde_json::Value) -> Result<(), String> {
        let Some(value) = raw.get("artifactConfig") else {
            return Ok(());
        };
        // pi's guard is `!value || typeof value !== "object" || Array.isArray(value)`, so `null`
        // is refused too — JS `!null` is true.
        let Some(obj) = value.as_object().filter(|_| !value.is_null()) else {
            return Err("config.artifactConfig must be a JSON object".to_string());
        };
        let Some(days) = obj.get("cleanupDays") else {
            return Ok(());
        };
        if days.is_null() {
            // `cleanupDays !== undefined` is TRUE for an explicit JSON `null`, which then fails
            // `typeof === "number"`.
            return Err(
                "config.artifactConfig.cleanupDays must be a non-negative integer".to_string(),
            );
        }
        if days.as_u64().is_none() {
            return Err(
                "config.artifactConfig.cleanupDays must be a non-negative integer".to_string(),
            );
        }
        Ok(())
    }

    /// pi `validateMissionStoreConfig(config.missions)` (`extension/config.ts:25`) — the
    /// unknown-key/wrong-type check upstream runs on every config read, applied to the RAW config
    /// JSON so an unknown key inside the `missions` block is refused rather than silently dropped
    /// by serde's field matching.
    ///
    /// # Errors
    ///
    /// The upstream refusal text (`config.missions.<key> is unknown`, `… must be boolean`, `…
    /// must be a positive integer`).
    pub fn validate_missions(raw: &serde_json::Value) -> Result<(), String> {
        crate::missions::validate_mission_store_config(raw.get("missions"), "config.missions")
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Every raw-config validator whose failure upstream treats as fatal — pi `validateConfig`
    /// (`extension/config.ts:131-181` @v0.68.0), run by `readConfigForUpdate` on every read, whose
    /// throw `loadConfig` (`:218-236`) turns into "log and use the defaults". The loader
    /// (`crates/cyrup/src/subagent_config.rs`) calls this and does exactly that.
    ///
    /// Before this existed the loader called ONLY [`Self::validate_missions`]; the other three were
    /// written, documented as "must be refused at config load", and never called — so a typo'd
    /// `authorityPolicy` action (`stopRuns` for `stopRun`), an unknown `artifactDir`, or a negative
    /// `artifactConfig.cleanupDays` was dropped by serde without a word.
    ///
    /// Order is upstream's: `artifactDir` (`:152`), then `missions` (`:162`), `authorityPolicy`
    /// (`:163`), `artifactConfig` (`:167`), so a file with two problems reports the one pi would.
    ///
    /// # Errors
    ///
    /// The first failing validator's own field-naming message.
    pub fn validate_raw_config(raw: &serde_json::Value) -> Result<(), String> {
        // SUBA-128 — upstream checks `checkpointBeforeDeadlineMs` (`extension/config.ts:145-151`)
        // ahead of `artifactDir` (`:155`).
        Self::validate_checkpoint_before_deadline_ms(raw)?;
        Self::validate_artifact_dir(raw)?;
        // SUBA-162 — upstream checks `asyncWidgetCollapsed` (`extension/config.ts:187`) and
        // `asyncWidgetLayout` (`:190`) @ad11b7ab after `artifactDir` (`:174`) and before
        // `toolActivation` (`:196`); the checks between them upstream are not ported.
        Self::validate_async_widget_collapsed(raw)?;
        Self::validate_async_widget_layout(raw)?;
        // SUBA-153 — upstream checks `toolActivation` (`extension/config.ts:178-180` @v0.76.1)
        // after `artifactDir` (`:162`) and before `validateMissionStoreConfig` (`:181`); the
        // checks between them upstream are not ported.
        Self::validate_tool_activation(raw)?;
        Self::validate_missions(raw)?;
        Self::validate_authority_policy(raw)?;
        // SUBA-152 — `validateDisabledFeatures(config.disabledFeatures)`
        // (`extension/config.ts:185` @v0.75.0), which upstream runs AFTER `validateAuthorityPolicy`
        // (`:182`) and BEFORE `validateArtifactConfig` (`:187`) — so a file with problems in two
        // of the three reports the one pi would. (`validatePermissionConfig` `:183` and
        // `validateScheduledRunsConfig` `:184` sit in between upstream and are not ported, which
        // is why this lands directly between the two neighbours this chain does have.)
        Self::validate_disabled_features(raw)?;
        Self::validate_artifact_config(raw)?;
        // SUBA-119 — `validateModelResponseAliases(config.modelResponseAliases)`
        // (`extension/config.ts:176`), which upstream runs AFTER `validateArtifactConfig` (`:173`),
        // so a file with both problems reports the one pi would.
        Self::validate_model_response_aliases(raw)?;
        // SUBA-178 — `validateRunnerLaunchersConfig(config.runnerLaunchers)` is the LAST call in
        // upstream's `validateConfig` (`extension/config.ts:211` @ad11b7ab), after
        // `validateModelResponseAliases`; `validateMainWindowRenderer` and
        // `validateOrcaProgressTabs` sit between them upstream and are not ported.
        Self::validate_runner_launchers(raw)?;
        Ok(())
    }

    /// SUBA-178 — pi `validateRunnerLaunchersConfig` (`extension/config.ts:106-116` @ad11b7ab) on
    /// the RAW config JSON, so a wrong-shaped map is refused (the key is fail-closed) instead of
    /// being dropped by serde.
    ///
    /// # Errors
    ///
    /// Upstream's own message, from
    /// [`crate::runner_launcher::validate_runner_launchers_config`].
    pub fn validate_runner_launchers(raw: &serde_json::Value) -> Result<(), String> {
        crate::runner_launcher::validate_runner_launchers_config(raw.get("runnerLaunchers"))
    }

    /// SUBA-166 — what to do with a `config.json` that exists but failed
    /// [`Self::validate_raw_config`] (or the typed parse): pi's `loadConfig`
    /// (`extension/config.ts:226-240` @v0.75.0) rethrows the validation error when the raw object
    /// holds any [`FAIL_CLOSED_CONFIG_KEYS`] key, and only otherwise logs it and returns `{}`.
    ///
    /// Presence is what counts, exactly as upstream's `Object.hasOwn` does — the value is already
    /// known to be part of a file that failed validation, and an explicit `null` is still a
    /// declaration the operator made.
    ///
    /// A non-object `raw` is [`InvalidConfigDisposition::DefaultWithWarning`]: upstream's
    /// fail-closed test runs only after the re-read parses to a non-array object
    /// (`extension/config.ts:234`), and a file that is not a JSON object declares no key at all.
    #[must_use]
    pub fn invalid_config_disposition(raw: &serde_json::Value) -> InvalidConfigDisposition {
        let Some(object) = raw.as_object() else {
            return InvalidConfigDisposition::DefaultWithWarning;
        };
        let present: Vec<&'static str> = FAIL_CLOSED_CONFIG_KEYS
            .into_iter()
            .filter(|key| object.contains_key(*key))
            .collect();
        if present.is_empty() {
            InvalidConfigDisposition::DefaultWithWarning
        } else {
            InvalidConfigDisposition::Refuse(present)
        }
    }

    /// SUBA-119 — pi `validateModelResponseAliases(config.modelResponseAliases)`
    /// (`extension/config.ts:176` @v0.71.0), applied to the RAW config JSON for the same reason
    /// [`Self::validate_missions`] is: serde alone would accept a wrong-shaped value by dropping
    /// it, and a dropped alias map leaves the run the operator was unblocking failing with the
    /// identical `model_verification_failed` error and no clue why the declaration had no effect.
    ///
    /// # Errors
    ///
    /// Upstream's own message, from
    /// [`crate::exec::model_verification::validate_model_response_aliases`].
    pub fn validate_model_response_aliases(raw: &serde_json::Value) -> Result<(), String> {
        crate::exec::model_verification::validate_model_response_aliases(
            raw.get("modelResponseAliases"),
            "config.modelResponseAliases",
        )
    }

    /// SUBA-128 — pi `validateConfig`'s `checkpointBeforeDeadlineMs` gate
    /// (`extension/config.ts:145-151` @v0.71.0): absent, or a positive integer no larger than
    /// `2147483647` (the largest delay a JavaScript timer honours, kept so a config written for
    /// one side means the same on the other).
    ///
    /// # Errors
    ///
    /// Upstream's own sentence for anything else.
    pub fn validate_checkpoint_before_deadline_ms(raw: &serde_json::Value) -> Result<(), String> {
        match raw.get("checkpointBeforeDeadlineMs") {
            None => Ok(()),
            Some(value) if checkpoint_before_deadline_ms_value(value).is_some() => Ok(()),
            Some(_) => Err(
                "config.checkpointBeforeDeadlineMs must be a positive integer no larger than 2147483647"
                    .to_string(),
            ),
        }
    }

    /// SUBA-128 — the configured `checkpointBeforeDeadlineMs` default, `None` when absent (or, as
    /// only a config that skipped [`Self::validate_raw_config`] could be, invalid).
    #[must_use]
    pub fn checkpoint_before_deadline_ms(&self) -> Option<u64> {
        self.checkpoint_before_deadline_ms
            .as_ref()
            .and_then(checkpoint_before_deadline_ms_value)
    }

    /// Non-fatal diagnostics for a raw `config.json` object: every key this port does not read.
    ///
    /// `[CYRUP-DELTA]`: upstream ignores an unknown top-level key silently — but upstream READS
    /// every key it declares. This port does not, so the same silence would hide a key the user
    /// set from the pi docs and that does nothing here. Two messages:
    ///
    /// - a key upstream declares at v0.68.0 (`shared/types.ts:2596-2690`) that this port has not
    ///   ported: `'<key>' is not supported by this port (<what it would drive>); it has no
    ///   effect`;
    /// - any other key: `unknown key '<key>' (ignored)` — a typo, or a key from another tool.
    ///
    /// The known set is read off the struct's own serde field list
    /// ([`crate::discovery::key_census::struct_fields`]), so it cannot drift from what the typed
    /// parse actually consumes.
    #[must_use]
    pub fn config_warnings(raw: &serde_json::Value) -> Vec<String> {
        let Some(object) = raw.as_object() else {
            return Vec::new();
        };
        let known = crate::discovery::key_census::struct_fields::<Self>();
        let key_census = crate::discovery::key_census::census(object, known, &UNPORTED_CONFIG_KEYS);
        let mut warnings: Vec<String> = key_census
            .unported
            .iter()
            .map(|(key, landing)| {
                format!("'{key}' is not supported by this port ({landing}); it has no effect")
            })
            .collect();
        warnings.extend(
            key_census
                .unknown
                .iter()
                .map(|key| format!("unknown key '{key}' (ignored)")),
        );
        // SUBA-061 — the three keys held raw so one bad value cannot fail the whole parse. Each
        // is resolved per key, and a value that resolves to the default says so here.
        if let Some(value) = raw.get("asyncWidget")
            && !value.is_boolean()
        {
            // [CYRUP-DELTA] upstream's `config.asyncWidget !== false` silently treats any
            // non-`false` value as "on".
            warnings.push(format!(
                "config.asyncWidget must be a boolean; {value} leaves the async-jobs widget on"
            ));
        }
        if let Some(value) = raw.get("inlineToolDisplay")
            && !matches!(value.as_str(), Some("rich" | "summary"))
        {
            // [CYRUP-DELTA] upstream has no validator: anything but "summary" is rich, silently.
            warnings.push(format!(
                r#"config.inlineToolDisplay must be "rich" or "summary"; {value} renders "rich""#
            ));
        }
        match crate::tui::fleet::validate_fleet_keybindings(raw.get("fleetKeybindings")) {
            // Upstream THROWS here and `loadConfig` then discards the whole file; the key is held
            // raw precisely so this port can refuse only it. [CYRUP-DELTA] in blast radius only —
            // the message is upstream's, verbatim.
            Err(message) => {
                warnings.push(format!("{message}; the default Fleet keybindings apply"))
            }
            Ok(config) => {
                for (action, spec) in
                    crate::tui::fleet::FleetKeybindings::unmatchable_specs(&config)
                {
                    // [CYRUP-DELTA] pi's `matchesKey` simply never matches such a binding.
                    warnings.push(format!(
                        "config.fleetKeybindings.{}: '{spec}' is not a key this port can match (ignored)",
                        action.as_str()
                    ));
                }
            }
        }
        warnings
    }

    /// SUBA-061 — pi `const asyncWidgetEnabled = config.asyncWidget !== false`
    /// (`extension/index.ts:438` @v0.68.0): only the literal `false` turns the async-jobs widget
    /// off. Independent of [`Self::fleet_view`] (`shared/types.ts:2610`: *"Defaults to true,
    /// including when FleetView is enabled"*).
    #[must_use]
    pub fn async_widget_enabled(&self) -> bool {
        self.async_widget != Some(serde_json::Value::Bool(false))
    }

    /// SUBA-162 — pi `const asyncWidgetCollapsed = config.asyncWidgetCollapsed === true`
    /// (`extension/index.ts:294` @ad11b7ab).
    #[must_use]
    pub fn async_widget_collapsed(&self) -> bool {
        self.async_widget_collapsed == Some(serde_json::Value::Bool(true))
    }

    /// SUBA-162 — pi `const asyncWidgetLayout = config.asyncWidgetLayout ?? "adaptive"`
    /// (`extension/index.ts:295` @ad11b7ab). Only the literal `"rows"` selects
    /// [`crate::tui::render::AsyncWidgetLayout::Rows`]; a value
    /// [`Self::validate_async_widget_layout`] would refuse never gets this far on the load path.
    #[must_use]
    pub fn async_widget_layout(&self) -> crate::tui::render::AsyncWidgetLayout {
        match self.async_widget_layout.as_ref().and_then(|v| v.as_str()) {
            Some("rows") => crate::tui::render::AsyncWidgetLayout::Rows,
            _ => crate::tui::render::AsyncWidgetLayout::Adaptive,
        }
    }

    /// SUBA-061 — pi `summaryInlineToolDisplay = config.inlineToolDisplay === "summary"`
    /// (`extension/index.ts:439` @v0.68.0). Anything else — absent, `"rich"`, or an unknown value
    /// ([`Self::config_warnings`] reports that one) — is the rich renderer.
    #[must_use]
    pub fn inline_tool_display_summary(&self) -> bool {
        self.inline_tool_display
            .as_ref()
            .and_then(serde_json::Value::as_str)
            == Some("summary")
    }

    /// SUBA-061 — pi `resolveFleetKeybindings(config.fleetKeybindings)` (`tui/fleet.ts:50-56`
    /// @v0.68.0): per-action REPLACEMENT of the defaults. A block upstream's validator refuses
    /// resolves to the defaults entirely ([`Self::config_warnings`] names the problem).
    #[must_use]
    pub fn fleet_keybindings(&self) -> crate::tui::fleet::FleetKeybindings {
        match crate::tui::fleet::validate_fleet_keybindings(self.fleet_keybindings.as_ref()) {
            Ok(config) => crate::tui::fleet::FleetKeybindings::resolve(&config),
            Err(_) => crate::tui::fleet::FleetKeybindings::default(),
        }
    }

    /// The effective `parallel.maxTasks` (pi `ExtensionConfig.parallel?.maxTasks`), falling back to
    /// [`DEFAULT_PARALLEL_MAX_TASKS`] (8) when the nested `parallel` object — or its `maxTasks`
    /// field — is omitted.
    #[must_use]
    pub fn parallel_max_tasks(&self) -> u32 {
        self.parallel
            .as_ref()
            .and_then(|p| p.max_tasks)
            .unwrap_or(DEFAULT_PARALLEL_MAX_TASKS)
    }

    /// The effective `parallel.concurrency` (pi `ExtensionConfig.parallel?.concurrency`), falling
    /// back to [`DEFAULT_PARALLEL_CONCURRENCY`] (4) when the nested `parallel` object — or its
    /// `concurrency` field — is omitted.
    #[must_use]
    pub fn parallel_concurrency(&self) -> u32 {
        self.parallel
            .as_ref()
            .and_then(|p| p.concurrency)
            .unwrap_or(DEFAULT_PARALLEL_CONCURRENCY)
    }

    /// The per-run dynamic-fanout item cap (pi `ExtensionConfig.chain?.dynamicFanout?.maxItems`),
    /// or `None` when unconfigured (the fan-out subsystem then applies its own hard default).
    #[must_use]
    pub fn dynamic_fanout_max_items(&self) -> Option<u32> {
        self.chain
            .as_ref()
            .and_then(|c| c.dynamic_fanout.as_ref())
            .and_then(|d| d.max_items)
    }
}

// -------------------------------------------------------------------------------------------
// HookSpec (func-SA §4.7; arch-SA §3.8) — the canonical definition
// -------------------------------------------------------------------------------------------

/// A configured external hook command: invoked with a JSON payload on stdin, expecting a JSON
/// response on stdout (func-SA §4.7 `HookSpec`; §5.3 R-SA-034/R-SA-063).
///
/// This is the **canonical** definition arch-SA §2.2 designates for `registration/mod.rs`, and the
/// only one: [`crate::spawn::worktree::HookSpec`] is a type alias to it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookSpec {
    /// The executable to invoke.
    pub command: PathBuf,
    /// Arguments passed to `command`, before the JSON-on-stdin payload.
    pub args: Vec<String>,
}

// -------------------------------------------------------------------------------------------
// Nested config objects (pi shared/types.ts:829-882) — the shapes pi's ExtensionConfig nests
// -------------------------------------------------------------------------------------------

/// SUBA-016 - pi `ScheduledRunsConfig` (`shared/types.ts:2501-2506` @v0.68.0).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledRunsConfig {
    /// pi `enabled?` (`:2502`) - a TRI-STATE. See
    /// [`SubagentExtensionConfig::scheduled_runs_enabled`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// pi `maxPending?` (`:2503`) - the cap on schedules with pending work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pending: Option<u32>,
    /// pi `storeRoot?` (`:2505`): *"Absolute or `~/` root for per-project durable schedules."*
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store_root: Option<std::path::PathBuf>,
}

/// pi `TopLevelParallelConfig` (shared/types.ts:1715-1718): the nested `parallel: { maxTasks?, concurrency? }`
/// object of [`SubagentExtensionConfig`]. Both fields are optional; an omitted field defers to the
/// hardcoded pi default via [`SubagentExtensionConfig::parallel_max_tasks`] /
/// [`SubagentExtensionConfig::parallel_concurrency`].
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TopLevelParallelConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tasks: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
}

/// SCOPE_3j — pi `ExtensionConfig.modelExclusions` (`shared/types.ts:2560-2563`): the nested
/// `modelExclusions: { defaultTtlMs? }` object of [`SubagentExtensionConfig`].
///
/// A nested object rather than a flat `modelExclusionsDefaultTtlMs` key, matching upstream's shape
/// and this struct's own house style for optional knobs (`parallel`, `chain`, `control`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelExclusionsConfig {
    /// pi `defaultTtlMs`. Validated by
    /// [`crate::exec::model_exclusions::validate_model_exclusions_config`] before it can reach the
    /// store, with upstream's own config-layer message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_ttl_ms: Option<i64>,
}

/// SCOPE_9 — pi `ExtensionConfig.capacity` (`extension/config.ts:86-98` @v0.66.0): the nested
/// `capacity: { abandonedSlotReleaseAfterMs? }` object of [`SubagentExtensionConfig`].
///
/// Validated by [`crate::background::active_async_capacity::validate_capacity_config`] before the
/// extension finishes coming up, with upstream's own config-layer message — the same shape
/// [`ModelExclusionsConfig`] has.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CapacityConfig {
    /// pi `capacity.abandonedSlotReleaseAfterMs`: how long a FAILED run whose runner pid is
    /// confirmed gone may sit on its capacity slot before reconciliation reclaims it — or the
    /// literal JSON `false`, meaning never reclaim on that ladder at all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub abandoned_slot_release_after_ms: Option<AbandonedSlotRelease>,
}

/// SCOPE_9 — the THREE-STATE `capacity.abandonedSlotReleaseAfterMs` value.
///
/// `Option<AbandonedSlotRelease>` is genuinely three states, and collapsing any two of them is the
/// bug this type exists to make unrepresentable:
///
/// | JSON | Rust | meaning |
/// |---|---|---|
/// | key absent | `None` | unset — falls through to `DEFAULT_ABANDONED_SLOT_RELEASE_AFTER_MS` (20 min) |
/// | `false` | `Some(Never)` | the abandoned-timeout ladder is DISABLED; an unknown-proof slot is kept forever |
/// | `900000` | `Some(After(900_000))` | an explicit threshold in milliseconds |
///
/// An `Option<Duration>` cannot express `Never`, and a `0` sentinel would collide with upstream's
/// "not a positive integer ⇒ use the default" rung (`active-async-capacity.ts:87`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbandonedSlotRelease {
    /// JSON `false` — pi's `value === false` arm (`active-async-capacity.ts:86`). NEVER release an
    /// abandoned slot on the timeout ladder.
    Never,
    /// JSON integer milliseconds.
    After(i64),
}

/// Emits `false` or the bare number — never an object, never a tagged variant.
///
/// Hand-written because `#[serde(untagged)]` on an enum with a unit variant cannot produce the
/// literal `false`. The in-crate precedent for a hand-written pair is
/// [`crate::background::terminal_run_index::TerminalIndexVersion`].
impl serde::Serialize for AbandonedSlotRelease {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Never => serializer.serialize_bool(false),
            Self::After(ms) => serializer.serialize_i64(*ms),
        }
    }
}

/// Deserializes **through** the validator, the discipline
/// [`crate::identity::SessionId`]'s own `Deserialize` states: a shape upstream would reject is a
/// hard error here rather than a silently-normalized value.
///
/// `true` is an error because upstream's guard is `value !== false` — the literal `true` falls into
/// its "not a number" arm and is refused by `validateCapacityConfig`
/// (`extension/config.ts:89-97`), never silently treated as "enabled".
impl<'de> serde::Deserialize<'de> for AbandonedSlotRelease {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = AbandonedSlotRelease;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("`false` or an integer number of milliseconds")
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                if value {
                    Err(E::custom(
                        "config.capacity.abandonedSlotReleaseAfterMs must be false or an integer",
                    ))
                } else {
                    Ok(AbandonedSlotRelease::Never)
                }
            }

            fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Self::Value, E> {
                Ok(AbandonedSlotRelease::After(value))
            }

            fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
                i64::try_from(value)
                    .map(AbandonedSlotRelease::After)
                    .map_err(|_| E::custom("abandonedSlotReleaseAfterMs does not fit in an i64"))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// pi `ExtensionChainConfig` (shared/types.ts:1720-1724): the nested `chain: { dynamicFanout?: { maxItems? } }`
/// object of [`SubagentExtensionConfig`].
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ExtensionChainConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamic_fanout: Option<DynamicFanoutConfig>,
}

/// The `chain.dynamicFanout` object (pi shared/types.ts:835-837): the per-run cap on how many items a
/// dynamic fan-out step may expand to.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DynamicFanoutConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_items: Option<u32>,
}

/// One control-notice event class (pi `ControlEventType`, shared/types.ts:157): the two activity-state
/// transitions a run may raise a control notice for. Serializes as `active_long_running` /
/// `needs_attention` (matching pi's string union and [`crate::background::ActivityState`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlEventType {
    ActiveLongRunning,
    NeedsAttention,
}

/// One control-notice delivery channel (pi `ControlNotificationChannel`, shared/types.ts:158). Serializes
/// as `event` / `async` / `intercom`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ControlNotificationChannel {
    Event,
    Async,
    Intercom,
}

/// pi `ControlConfig` (shared/types.ts:160-169): the live-control notice thresholds/channels nested under
/// [`SubagentExtensionConfig::control`]. Every field is optional; pi's `resolveControlConfig`
/// derives a fully-defaulted `ResolvedControlConfig` from this plus per-call overrides. This crate
/// carries the raw config shape faithfully so the resolved view (owned by the control-notice
/// subsystem, `tui/notices.rs`) can be produced from it.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ControlConfig {
    /// Master enable/disable for control notices (pi `ControlConfig.enabled`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Idle time (ms) after which a run is flagged `needs_attention` (pi `needsAttentionAfterMs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_attention_after_ms: Option<u64>,
    /// Elapsed time (ms) after which a still-running run raises an `active_long_running` notice (pi
    /// `activeNoticeAfterMs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_notice_after_ms: Option<u64>,
    /// Turn count after which an `active_long_running` notice is raised (pi `activeNoticeAfterTurns`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_notice_after_turns: Option<u64>,
    /// Token count after which an `active_long_running` notice is raised (pi `activeNoticeAfterTokens`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_notice_after_tokens: Option<u64>,
    /// Consecutive failed tool attempts that escalate a run to `needs_attention` (pi
    /// `failedToolAttemptsBeforeAttention`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_tool_attempts_before_attention: Option<u32>,
    /// Which event classes to actually notify on (pi `notifyOn`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_on: Option<Vec<ControlEventType>>,
    /// Which channels to deliver notices through (pi `notifyChannels`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notify_channels: Option<Vec<ControlNotificationChannel>>,
}

/// pi `ProactiveSkillSubagentsConfig` (shared/types.ts:1726-1731): the tuning knobs for proactive
/// skill-subagent suggestions.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ProactiveSkillSubagentsConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    // These are `i64`, not `u32`, so that an out-of-range value REACHES the guard instead of
    // failing deserialization. `positive_integer` (discovery/skills.rs:412) already filters
    // `>= 1` and is written for `i64`, matching upstream's `positiveInteger`
    // (proactive-skills.ts:32-36), which returns `undefined` for a non-positive value and lets
    // the caller fall back to the default while KEEPING the rest of the file.
    //
    // With `u32`, serde rejected `-1` before the guard ever ran, and
    // `load_subagent_extension_config` (crates/cyrup/src/subagent_config.rs) discards the WHOLE
    // config.json on any deserialization error — so one bad value silently dropped every other
    // setting in the file (parallel.maxTasks, control.*, chain.dynamicFanout.maxItems,
    // worktreeSetupHook, maxSubagentDepth, globalConcurrencyLimit).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_references: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_recommendations: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preferred_agent: Option<String>,
}

/// pi `proactiveSkillSubagents?: ProactiveSkillSubagentsConfig | false` (shared/types.ts:1779, interface at :1726-1731): either a
/// tuning-knob object, or the literal `false` to disable the feature entirely. Deserialized
/// untagged so both a JSON object and a bare `false` parse.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum ProactiveSkillSubagents {
    /// The literal `false` (or `true`) form — `false` disables the feature.
    Toggle(bool),
    /// The full config-object form.
    Config(ProactiveSkillSubagentsConfig),
}

impl ProactiveSkillSubagents {
    /// Whether proactive skill-subagent suggestions are enabled: `false` when set to the literal
    /// `false`, or when the config object's own `enabled` field is `Some(false)`; otherwise enabled
    /// (pi treats a bare object or an omitted `enabled` as on).
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        match self {
            ProactiveSkillSubagents::Toggle(on) => *on,
            ProactiveSkillSubagents::Config(cfg) => cfg.enabled.unwrap_or(true),
        }
    }
}

// -------------------------------------------------------------------------------------------
// SubagentsSettingsView (func-SA §4.7; arch-SA §3.8) — tier 2 of R-SA-133
// -------------------------------------------------------------------------------------------

/// The namespaced `subagents` settings slice — tier **2** of R-SA-133's five-tier precedence,
/// below inline per-call overrides and above this extension's own `config.json` (tier 3).
///
/// # There is exactly ONE on-disk source for this, and its precedence is upstream's (SUBA-071)
///
/// This doc comment used to say the view was "read via `SettingsManager::effective().get(
/// \"subagents\")` and written back via `SettingsManager::set_nested`". **No such read or write
/// has ever existed in this crate** — `rg 'SettingsManager|effective\(\)' crates/cyrup-ext-subagents/src`
/// matches only prose — and the claim caused **SUBA-071** to be filed against a two-store
/// divergence that is not there. The stale sentence is deleted rather than softened, because a
/// doc comment describing a read path that does not exist is indistinguishable, to a reader, from
/// one that does.
///
/// The single real source is the pair of `subagents`-blocked `settings.json` files the discovery
/// path reads — `~/.cyrup/agents/settings.json` (user) and `<project_root>/.cyrup/agents/settings.json`
/// (project) — layered by [`crate::discovery::load_layered_subagent_settings`] with **project
/// beating user on every scalar and every per-agent override name**. That is upstream's own rule
/// and upstream's own pair of files: pi resolves `subagents.defaultModel` at
/// `agents/agents.ts:924-931` @v0.43.0 (`projectSettings.defaultModel !== undefined` → project
/// scope, else user), `defaultThinking` at `:949-951` and `defaultExtensions` at `:969-971`, from
/// `getUserAgentSettingsPath()` (`:674-676`) and `getProjectAgentSettingsPath(cwd)` (`:678-681`).
/// So there is nothing to merge and no precedence to invent: [`Self::from_subagent_settings`] is
/// the ONLY constructor that carries real data, and its input is that already-layered result.
///
/// `~/.cyrup/agent/settings.json` — `cyrup_config::Dirs::settings_path()`, the binary's own
/// layered settings document — is a **different file that this crate never reads**. See
/// [`profiles`]'s R-SA-141 note for the one place a store-based writer was deleted for aiming at
/// it.
///
/// Distinct in shape from [`crate::discovery::types::SubagentSettings`] (which `discovery/`'s own
/// `parse_subagent_settings` produces for the discovery/merge pipeline's consumption,
/// `overrides: BTreeMap<String, AgentOverrideConfig>`): this view flattens `disable_builtins`/
/// `disable_thinking` to concrete, already-defaulted `bool`s (rather than `Option<bool>`) and
/// renames `overrides` to `agent_overrides: HashMap<...>` per arch-SA §3.8's own field list —
/// [`SubagentsSettingsView::from_subagent_settings`] performs that one conversion in one place so
/// the two shapes never silently drift out of sync with each other.
#[derive(Clone, Debug, Default)]
pub struct SubagentsSettingsView {
    /// `subagents.defaultModel` — the fallback model name applied when neither an inline call
    /// override nor a per-agent override nor the agent's own frontmatter supplies one.
    pub default_model: Option<String>,
    /// `subagents.overrides.<name>` — per-agent settings-layer override deltas (R-SA-010/011/012),
    /// keyed by the agent's runtime name.
    pub agent_overrides: HashMap<String, AgentOverrideConfig>,
    /// `subagents.disableBuiltins` — when `true`, the builtin-scope tier of agent discovery
    /// (R-SA-001) is excluded entirely. Defaults to `false` when unset in settings.
    pub disable_builtins: bool,
    /// `subagents.disableThinking` — when `true`, extended-thinking is force-disabled for every
    /// resolved agent unless a same-scope override explicitly re-sets `thinking` (R-SA-012).
    /// Defaults to `false` when unset in settings.
    pub disable_thinking: bool,
}

impl SubagentsSettingsView {
    /// Convert `discovery`'s already-parsed [`crate::discovery::types::SubagentSettings`] (the
    /// shape `discovery::parse_subagent_settings` produces from raw settings JSON) into this
    /// module's `arch-SA §3.8` view shape — the one place the two representations' field-name/
    /// optionality differences are reconciled, so `registration/`'s precedence resolution and
    /// `discovery/`'s override-application pipeline are guaranteed to observe an identical
    /// underlying `subagents.*` settings value, never two independently-parsed copies that could
    /// disagree.
    #[must_use]
    pub fn from_subagent_settings(settings: &crate::discovery::types::SubagentSettings) -> Self {
        Self {
            default_model: settings.default_model.clone(),
            agent_overrides: settings
                .overrides
                .iter()
                .map(|(name, cfg)| (name.clone(), cfg.clone()))
                .collect(),
            disable_builtins: settings.disable_builtins.unwrap_or(false),
            disable_thinking: settings.disable_thinking.unwrap_or(false),
        }
    }

    /// The settings-layer override delta for one agent's runtime name, if any (R-SA-010's
    /// custom-agent-vs-builtin branch is applied by `discovery::merge`, not here — this accessor
    /// only looks the delta up).
    pub fn override_for(&self, agent_name: &str) -> Option<&AgentOverrideConfig> {
        self.agent_overrides.get(agent_name)
    }
}

// -------------------------------------------------------------------------------------------
// Five-tier config-precedence resolution (R-SA-133)
// -------------------------------------------------------------------------------------------

/// One resolved field's value, tagged with **which tier of R-SA-133's five-tier precedence chain
/// actually supplied it** — mirrors [`crate::discovery::types::AgentModelSourceInfo`]'s pattern of
/// carrying provenance alongside a resolved value, applied here to the config layer generally
/// rather than only to `model`, so `/subagents-doctor` (R-SA-131) and other diagnostic surfaces
/// can report *why* a given effective value was chosen without re-deriving the precedence walk a
/// second time.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConfigTier {
    /// Tier 1: an inline per-call tool/slash-command override.
    InlineCallOverride,
    /// Tier 2: `subagents.agentOverrides.<name>` / `subagents.defaultModel` from the layered
    /// `cyrup-config` settings view.
    Settings,
    /// Tier 3: this extension's own `config.json`.
    ExtensionConfig,
    /// Tier 4: the agent's own on-disk frontmatter default.
    AgentFrontmatter,
    /// Tier 5: this crate's hardcoded extension default.
    HardcodedDefault,
}

/// One field's resolved value plus the tier that supplied it (R-SA-133 provenance).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedField<T> {
    pub value: T,
    pub tier: ConfigTier,
}

/// The five-tier field-level precedence resolver at the exact heart of R-SA-133: given up to four
/// candidate `Option<T>` values — one per tier, from highest to lowest precedence — plus a
/// mandatory tier-5 hardcoded fallback, return the first `Some` candidate encountered (highest
/// precedence wins) tagged with the [`ConfigTier`] it came from.
///
/// This is the single, explicit precedence chain every field this crate resolves through the five
/// tiers is expected to route through, rather than each call site re-deriving its own `.or_else`
/// chain (which could silently reorder tiers or drop one). `None` at any tier means "this tier had
/// nothing to say about this field," matching the general shape of tiers 1/2/3/4 (an inline call
/// may omit the field, settings may have no override for this agent, `config.json` may not
/// mention it, and the agent's own frontmatter field is itself an `Option<T>`) — the fifth
/// argument is deliberately a plain `T`, not `Option<T>`, since tier 5 (this crate's own hardcoded
/// default) MUST always have a concrete value to fall back to; a caller with no reasonable
/// hardcoded default should not be calling this resolver for that field at all.
///
/// # Examples
///
/// ```
/// use cyrup_ext_subagents::registration::{resolve_field, ConfigTier};
///
/// // Tier 1 (inline) wins over everything else when present.
/// let resolved = resolve_field(Some("inline-model"), Some("settings-model"), None, None, "default-model");
/// assert_eq!(resolved.value, "inline-model");
/// assert_eq!(resolved.tier, ConfigTier::InlineCallOverride);
///
/// // No inline/settings/config.json/frontmatter value: falls all the way to the hardcoded default.
/// let resolved = resolve_field::<&str>(None, None, None, None, "default-model");
/// assert_eq!(resolved.value, "default-model");
/// assert_eq!(resolved.tier, ConfigTier::HardcodedDefault);
/// ```
pub fn resolve_field<T>(
    inline_call_override: Option<T>,
    settings: Option<T>,
    extension_config: Option<T>,
    agent_frontmatter: Option<T>,
    hardcoded_default: T,
) -> ResolvedField<T> {
    if let Some(value) = inline_call_override {
        return ResolvedField {
            value,
            tier: ConfigTier::InlineCallOverride,
        };
    }
    if let Some(value) = settings {
        return ResolvedField {
            value,
            tier: ConfigTier::Settings,
        };
    }
    if let Some(value) = extension_config {
        return ResolvedField {
            value,
            tier: ConfigTier::ExtensionConfig,
        };
    }
    if let Some(value) = agent_frontmatter {
        return ResolvedField {
            value,
            tier: ConfigTier::AgentFrontmatter,
        };
    }
    ResolvedField {
        value: hardcoded_default,
        tier: ConfigTier::HardcodedDefault,
    }
}

/// The four candidate inputs a single [`resolve_field`] call needs for one field, named per
/// R-SA-133's own tier vocabulary rather than positionally — used by
/// [`resolve_effective_config`]'s per-field call sites so each is self-documenting about which
/// tier's data it is threading through, and by callers in other subsystems (`exec/`,
/// `spawn/`) that need the same five-tier walk for a field this struct does not itself cover
/// (e.g. per-call `model_override`), without re-deriving [`resolve_field`]'s own precedence order.
#[derive(Clone, Debug, Default)]
pub struct FieldCandidates<T> {
    pub inline_call_override: Option<T>,
    pub settings: Option<T>,
    pub extension_config: Option<T>,
    pub agent_frontmatter: Option<T>,
}

impl<T> FieldCandidates<T> {
    pub fn resolve(self, hardcoded_default: T) -> ResolvedField<T> {
        resolve_field(
            self.inline_call_override,
            self.settings,
            self.extension_config,
            self.agent_frontmatter,
            hardcoded_default,
        )
    }
}

/// Per-call inline overrides relevant to the whole-config resolution
/// [`resolve_effective_config`] performs (R-SA-133 tier 1). Every field is `Option` because an
/// inline call/slash-command invocation may specify none, some, or all of them; an absent field
/// falls through to tier 2 (settings) and below, exactly as [`resolve_field`] implements.
#[derive(Clone, Debug, Default)]
pub struct InlineConfigOverrides {
    pub model: Option<String>,
    pub max_subagent_depth: Option<u32>,
    pub global_concurrency_limit: Option<u32>,
    pub parallel_concurrency: Option<u32>,
    pub parallel_max_tasks: Option<u32>,
}

/// The subset of one [`crate::discovery::types::AgentDefinition`]'s own frontmatter fields that
/// participate in [`resolve_effective_config`]'s tier-4 candidates (func-SA §4.6: "agent
/// frontmatter defaults"). Kept as a small, explicit projection (rather than threading a whole
/// `&AgentDefinition` through) so this function's signature stays legible about exactly which
/// frontmatter fields feed the five-tier walk, and so a caller resolving config with no agent in
/// scope at all (e.g. a bare `/subagents-doctor` check) can pass [`AgentFrontmatterDefaults::default`]
/// without needing to fabricate a whole [`crate::discovery::types::AgentDefinition`].
#[derive(Clone, Debug, Default)]
pub struct AgentFrontmatterDefaults {
    pub model: Option<String>,
    pub max_subagent_depth: Option<u32>,
}

/// The fully-resolved effective configuration for one call/run, produced by
/// [`resolve_effective_config`]'s whole-struct walk over R-SA-133's five tiers. Each field carries
/// its resolved value plus [`ConfigTier`] provenance (mirroring
/// [`crate::discovery::types::AgentModelSourceInfo`]'s per-field provenance pattern, generalized
/// here across the whole config surface) so diagnostic/doctor tooling can report *why* a value was
/// chosen without re-running the walk.
#[derive(Clone, Debug)]
pub struct EffectiveConfig {
    pub model: ResolvedField<Option<String>>,
    pub max_subagent_depth: ResolvedField<u32>,
    pub global_concurrency_limit: ResolvedField<u32>,
    pub parallel_concurrency: ResolvedField<u32>,
    pub parallel_max_tasks: ResolvedField<u32>,
}

/// Resolve one call/run's effective configuration across all five R-SA-133 tiers in one pass,
/// given: the caller's inline overrides (tier 1), the layered `subagents.*` settings view (tier
/// 2, already narrowed to the specific agent being resolved for via
/// [`SubagentsSettingsView::override_for`] where applicable), this extension's own `config.json`
/// (tier 3), the target agent's frontmatter defaults (tier 4, `None` when resolving with no
/// specific agent in scope), and this module's hardcoded [`SubagentExtensionConfig::default`]
/// (tier 5, implicit — supplied by this function itself, never passed in, so a caller cannot
/// accidentally supply a *different* tier-5 default than every other call site uses).
///
/// `agent_name` selects which per-agent settings-override delta (if any) participates in tier 2
/// for `model`; `None` (no specific agent in scope, e.g. a doctor check or a global default
/// lookup) skips straight to `settings.default_model` for that field, matching R-SA-133's own
/// text ("`subagents.agentOverrides.<name>`/`subagents.defaultModel`" — the per-name override is
/// consulted first when a name is in scope, the flat default otherwise).
#[must_use]
pub fn resolve_effective_config(
    inline: &InlineConfigOverrides,
    settings: &SubagentsSettingsView,
    agent_name: Option<&str>,
    extension_config: &SubagentExtensionConfig,
    agent_frontmatter: &AgentFrontmatterDefaults,
) -> EffectiveConfig {
    let settings_model = agent_name
        .and_then(|name| settings.override_for(name))
        .and_then(|ov| match &ov.model {
            crate::discovery::types::OverrideField::Value(v) => Some(v.clone()),
            _ => None,
        })
        .or_else(|| settings.default_model.clone());

    // Tier 7: pi has NO per-agent `maxSubagentDepth` settings override (`BuiltinAgentOverrideConfig`,
    // agents.ts:82-100, carries none) — an earlier port invented one and consulted it here. The
    // settings tier therefore never supplies a max depth; it resolves from `config.json` (tier 3),
    // agent frontmatter (tier 4), or the hardcoded default (tier 5) instead.
    let settings_max_depth: Option<u32> = None;

    // `model`'s hardcoded (tier 5) default is "no model resolved" — `Option<String>::None` — so
    // this field's `T` for `resolve_field` is itself `Option<String>`, with every candidate
    // wrapped one level deeper (`Some(Some(v))` for "this tier supplies value `v`",
    // `None` for "this tier is silent"). This keeps the resolved-value type honest
    // (`ResolvedField<Option<String>>`, since even the hardcoded tier may legitimately produce
    // "no model") while every OTHER field below has a genuinely concrete, always-present
    // hardcoded default and stays a plain `T`.
    let model = FieldCandidates {
        inline_call_override: inline.model.clone().map(Some),
        settings: settings_model.map(Some),
        // `config.json` (`SubagentExtensionConfig`) does not itself carry a global default model
        // field (func-SA §4.7's `SubagentExtensionConfig` has no such field) — tier 3 is `None`
        // for `model` by construction, not an oversight.
        extension_config: None,
        agent_frontmatter: agent_frontmatter.model.clone().map(Some),
    }
    .resolve(None);

    let max_subagent_depth = FieldCandidates {
        inline_call_override: inline.max_subagent_depth,
        settings: settings_max_depth,
        extension_config: Some(extension_config.max_subagent_depth),
        agent_frontmatter: agent_frontmatter.max_subagent_depth,
    }
    .resolve(SubagentExtensionConfig::default().max_subagent_depth);

    let global_concurrency_limit = FieldCandidates {
        inline_call_override: inline.global_concurrency_limit,
        settings: None,
        extension_config: Some(extension_config.global_concurrency_limit),
        agent_frontmatter: None,
    }
    .resolve(SubagentExtensionConfig::default().global_concurrency_limit);

    let parallel_concurrency = FieldCandidates {
        inline_call_override: inline.parallel_concurrency,
        settings: None,
        extension_config: Some(extension_config.parallel_concurrency()),
        agent_frontmatter: None,
    }
    .resolve(SubagentExtensionConfig::default().parallel_concurrency());

    let parallel_max_tasks = FieldCandidates {
        inline_call_override: inline.parallel_max_tasks,
        settings: None,
        extension_config: Some(extension_config.parallel_max_tasks()),
        agent_frontmatter: None,
    }
    .resolve(SubagentExtensionConfig::default().parallel_max_tasks());

    EffectiveConfig {
        model,
        max_subagent_depth,
        global_concurrency_limit,
        parallel_concurrency,
        parallel_max_tasks,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;

    /// SUBA-162 — pi `validateConfig`'s `asyncWidgetCollapsed`/`asyncWidgetLayout` clauses
    /// (`extension/config.ts:187-191` @ad11b7ab) and their resolutions (`extension/index.ts:294-295`).
    /// Before the port both keys passed validation and drew `unknown key ... (ignored)`. Mutations
    /// killed: either validator dropped from `validate_raw_config`, the order swapped with
    /// `artifactDir`, and the accessors as `!= false` / `!= "adaptive"`.
    #[test]
    fn async_widget_collapsed_and_layout_are_parsed_validated_and_censused() {
        let validate = SubagentExtensionConfig::validate_raw_config;
        assert_eq!(
            validate(&serde_json::json!({"asyncWidgetCollapsed": "yes"})),
            Err("config.asyncWidgetCollapsed must be a boolean".to_string())
        );
        assert_eq!(
            validate(&serde_json::json!({"asyncWidgetCollapsed": null})),
            Err("config.asyncWidgetCollapsed must be a boolean".to_string())
        );
        assert_eq!(
            validate(&serde_json::json!({"asyncWidgetLayout": "grid"})),
            Err(r#"config.asyncWidgetLayout must be "adaptive" or "rows""#.to_string())
        );
        // Upstream's order: `artifactDir` (`:174`) before `asyncWidgetCollapsed` (`:187`), and
        // `asyncWidgetLayout` (`:190`) before `toolActivation` (`:196`).
        assert!(
            validate(&serde_json::json!({"artifactDir": "bad", "asyncWidgetCollapsed": 1}))
                .is_err_and(|e| e.starts_with("config.artifactDir"))
        );
        assert!(
            validate(&serde_json::json!({"asyncWidgetLayout": 1, "toolActivation": "lazy"}))
                .is_err_and(|e| e.starts_with("config.asyncWidgetLayout"))
        );

        let raw = serde_json::json!({"asyncWidgetCollapsed": true, "asyncWidgetLayout": "rows"});
        assert_eq!(validate(&raw), Ok(()));
        assert!(
            SubagentExtensionConfig::config_warnings(&raw)
                .iter()
                .all(|w| !w.contains("unknown key")),
            "{:?}",
            SubagentExtensionConfig::config_warnings(&raw)
        );
        let config: SubagentExtensionConfig = serde_json::from_value(raw).expect("parses");
        assert!(config.async_widget_collapsed());
        assert_eq!(
            config.async_widget_layout(),
            crate::tui::render::AsyncWidgetLayout::Rows
        );

        let defaults = SubagentExtensionConfig::default();
        assert!(!defaults.async_widget_collapsed());
        assert_eq!(
            defaults.async_widget_layout(),
            crate::tui::render::AsyncWidgetLayout::Adaptive
        );
        let explicit: SubagentExtensionConfig = serde_json::from_value(
            serde_json::json!({"asyncWidgetCollapsed": false, "asyncWidgetLayout": "adaptive"}),
        )
        .expect("parses");
        assert!(!explicit.async_widget_collapsed());
        assert_eq!(
            explicit.async_widget_layout(),
            crate::tui::render::AsyncWidgetLayout::Adaptive
        );
    }

    /// SUBA-061 — each raw-held key resolves on its own, with its own diagnostic, and a bad value
    /// never takes the rest of the config with it. Mutations killed: `async_widget_enabled` as
    /// `== Some(true)` (an absent key would then disable the widget), `inline_tool_display_summary`
    /// as `!= "rich"` (an unknown value would then be summary), and dropping any warning arm.
    #[test]
    fn the_three_raw_widget_keys_resolve_with_upstreams_defaults_and_warn_when_invalid() {
        let config = |raw: serde_json::Value| -> SubagentExtensionConfig {
            serde_json::from_value(raw).expect("the typed parse never fails on these keys")
        };
        assert!(SubagentExtensionConfig::default().async_widget_enabled());
        assert!(config(serde_json::json!({"asyncWidget": "no"})).async_widget_enabled());
        assert!(!config(serde_json::json!({"asyncWidget": false})).async_widget_enabled());
        assert!(!SubagentExtensionConfig::default().inline_tool_display_summary());
        assert!(
            !config(serde_json::json!({"inlineToolDisplay": "fancy"}))
                .inline_tool_display_summary()
        );
        assert!(
            config(serde_json::json!({"inlineToolDisplay": "summary"}))
                .inline_tool_display_summary()
        );
        assert_eq!(
            config(serde_json::json!({"fleetKeybindings": {"nope": ["x"]}})).fleet_keybindings(),
            crate::tui::fleet::FleetKeybindings::default(),
            "an invalid block resolves to the defaults"
        );

        let warnings = SubagentExtensionConfig::config_warnings(&serde_json::json!({
            "asyncWidget": "no",
            "inlineToolDisplay": "fancy",
            "fleetKeybindings": {"nope": ["x"]},
        }));
        assert_eq!(
            warnings,
            vec![
                r#"config.asyncWidget must be a boolean; "no" leaves the async-jobs widget on"#
                    .to_string(),
                r#"config.inlineToolDisplay must be "rich" or "summary"; "fancy" renders "rich""#
                    .to_string(),
                "config.fleetKeybindings.nope is not a supported Fleet action; the default Fleet \
                 keybindings apply"
                    .to_string(),
            ]
        );
        assert_eq!(
            SubagentExtensionConfig::config_warnings(
                &serde_json::json!({"fleetKeybindings": {"close": ["super+q"]}})
            ),
            vec![
                "config.fleetKeybindings.close: 'super+q' is not a key this port can match (ignored)"
                    .to_string()
            ]
        );
    }
    use crate::discovery::types::{AgentOverrideConfig, OverrideField, SubagentSettings};

    // -----------------------------------------------------------------------------------------
    // SubagentExtensionConfig defaults (tier 5)
    // -----------------------------------------------------------------------------------------

    /// SUBA-059 — pi `config.artifactConfig?.cleanupDays ?? DEFAULT_ARTIFACT_CONFIG.cleanupDays`
    /// (`extension/index.ts:369` @v0.47.1) plus `validateArtifactConfig`
    /// (`extension/config.ts:40-47`).
    ///
    /// THE USER ACTION: a user wants subagent transcripts kept for audit, or purged sooner, or not
    /// swept at all. Before the fix both sweeps passed the hardcoded 7-day constant and the config
    /// key did not exist on `SubagentExtensionConfig`, so `"artifactConfig": {"cleanupDays": 0}`
    /// was accepted into `config.json`, dropped by serde, and every extension load still deleted
    /// run inputs, outputs and JSONL older than a week — including the record of what a fan-out
    /// actually did.
    #[test]
    fn artifact_cleanup_days_round_trips_and_validates_like_upstream() {
        assert_eq!(
            SubagentExtensionConfig::default().artifact_cleanup_days(),
            crate::artifacts::DEFAULT_CLEANUP_DAYS,
            "an omitted key must fall back to pi's DEFAULT_ARTIFACT_CONFIG.cleanupDays"
        );

        let parsed: SubagentExtensionConfig =
            serde_json::from_value(serde_json::json!({ "artifactConfig": { "cleanupDays": 30 } }))
                .expect("config parses");
        assert_eq!(parsed.artifact_cleanup_days(), 30);

        // `0` is upstream's documented opt-out, not "delete everything".
        let disabled: SubagentExtensionConfig =
            serde_json::from_value(serde_json::json!({ "artifactConfig": { "cleanupDays": 0 } }))
                .expect("config parses");
        assert_eq!(disabled.artifact_cleanup_days(), 0);

        // Validation — upstream's exact texts.
        assert!(SubagentExtensionConfig::validate_artifact_config(&serde_json::json!({})).is_ok());
        assert_eq!(
            SubagentExtensionConfig::validate_artifact_config(&serde_json::json!({
                "artifactConfig": []
            }))
            .expect_err("an array is not an object"),
            "config.artifactConfig must be a JSON object"
        );
        for bad in [
            serde_json::json!("7"),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!(null),
        ] {
            assert_eq!(
                SubagentExtensionConfig::validate_artifact_config(&serde_json::json!({
                    "artifactConfig": { "cleanupDays": bad }
                }))
                .expect_err("cleanupDays must be a non-negative integer"),
                "config.artifactConfig.cleanupDays must be a non-negative integer",
                "value was {bad}"
            );
        }
    }

    #[test]
    fn subagent_extension_config_default_matches_func_sa_4_7_constants() {
        let cfg = SubagentExtensionConfig::default();
        // NOT a func-SA §4.7 constant like the numbers below it — this one is pi parity:
        // `resolveAsyncByDefault` (`config.ts:222-224`) is `!== false`, so an absent key is TRUE.
        assert!(
            cfg.async_by_default,
            "an absent `asyncByDefault` must background (pi `config.ts:222-224`)"
        );
        assert!(!cfg.force_top_level_async);
        assert_eq!(cfg.global_concurrency_limit, 20);
        assert_eq!(cfg.max_subagent_spawns_per_session, 40);
        assert_eq!(cfg.parallel_max_tasks(), 8);
        assert_eq!(cfg.parallel_concurrency(), 4);
        assert_eq!(cfg.max_subagent_depth, 2);
        assert!(cfg.parallel.is_none());
        assert!(cfg.control.is_none());
        assert!(cfg.chain.is_none());
        assert!(cfg.proactive_skill_subagents.is_none());
        assert!(cfg.default_session_dir.is_none());
        assert!(cfg.single_run_output_base_dir.is_none());
        assert!(cfg.worktree_base_dir.is_none());
        assert!(cfg.worktree_setup_hook.is_none());
        assert!(cfg.worktree_setup_hook_timeout_ms.is_none());
    }

    #[test]
    fn subagent_extension_config_round_trips_through_json() {
        let cfg = SubagentExtensionConfig {
            worktree_setup_hook: Some(PathBuf::from("./scripts/setup-worktree.mjs")),
            worktree_setup_hook_timeout_ms: Some(15_000),
            parallel: Some(TopLevelParallelConfig {
                max_tasks: Some(12),
                concurrency: Some(3),
            }),
            control: Some(ControlConfig {
                needs_attention_after_ms: Some(5_000),
                notify_on: Some(vec![ControlEventType::NeedsAttention]),
                notify_channels: Some(vec![ControlNotificationChannel::Async]),
                ..ControlConfig::default()
            }),
            chain: Some(ExtensionChainConfig {
                dynamic_fanout: Some(DynamicFanoutConfig {
                    max_items: Some(100),
                }),
            }),
            proactive_skill_subagents: Some(ProactiveSkillSubagents::Config(
                ProactiveSkillSubagentsConfig {
                    enabled: Some(true),
                    min_references: Some(2),
                    ..ProactiveSkillSubagentsConfig::default()
                },
            )),
            ..SubagentExtensionConfig::default()
        };
        let json = serde_json::to_string(&cfg).expect("serialize");
        let round_tripped: SubagentExtensionConfig =
            serde_json::from_str(&json).expect("deserialize");
        assert_eq!(cfg, round_tripped);
    }

    #[test]
    fn subagent_extension_config_deserializes_partial_json_with_defaults_for_rest() {
        // `#[serde(default)]` at the struct level: a partial JSON document (as a hand-edited
        // config.json realistically would be) fills every unspecified field from `Default`,
        // rather than failing to parse.
        let cfg: SubagentExtensionConfig =
            serde_json::from_str(r#"{"maxSubagentDepth": 5}"#).expect("deserialize partial");
        assert_eq!(cfg.max_subagent_depth, 5);
        assert_eq!(cfg.global_concurrency_limit, 20);
        assert_eq!(cfg.parallel_max_tasks(), 8);
    }

    #[test]
    fn subagent_extension_config_parses_pi_control_and_nested_parallel_shapes() {
        // The exact pi ExtensionConfig shape (shared/types.ts:864-882): nested `parallel {}`, `control {}`
        // with all eight keys, `chain.dynamicFanout.maxItems`, `proactiveSkillSubagents` as an
        // object, and `worktreeSetupHook` as a bare script-path string.
        let cfg: SubagentExtensionConfig = serde_json::from_str(
            r#"{
                "parallel": { "maxTasks": 16, "concurrency": 6 },
                "control": {
                    "enabled": true,
                    "needsAttentionAfterMs": 45000,
                    "activeNoticeAfterMs": 120000,
                    "activeNoticeAfterTurns": 8,
                    "activeNoticeAfterTokens": 50000,
                    "failedToolAttemptsBeforeAttention": 3,
                    "notifyOn": ["active_long_running", "needs_attention"],
                    "notifyChannels": ["event", "async", "intercom"]
                },
                "chain": { "dynamicFanout": { "maxItems": 250 } },
                "proactiveSkillSubagents": { "enabled": true, "minReferences": 2, "preferredAgent": "scout" },
                "worktreeSetupHook": "./scripts/setup-worktree.mjs"
            }"#,
        )
        .expect("deserialize pi-shaped config");

        // Nested parallel.
        assert_eq!(cfg.parallel_max_tasks(), 16);
        assert_eq!(cfg.parallel_concurrency(), 6);

        // Control block, all keys.
        let control = cfg.control.as_ref().expect("control present");
        assert_eq!(control.enabled, Some(true));
        assert_eq!(control.needs_attention_after_ms, Some(45_000));
        assert_eq!(control.active_notice_after_ms, Some(120_000));
        assert_eq!(control.active_notice_after_turns, Some(8));
        assert_eq!(control.active_notice_after_tokens, Some(50_000));
        assert_eq!(control.failed_tool_attempts_before_attention, Some(3));
        assert_eq!(
            control.notify_on.as_deref(),
            Some(
                [
                    ControlEventType::ActiveLongRunning,
                    ControlEventType::NeedsAttention
                ]
                .as_slice()
            )
        );
        assert_eq!(
            control.notify_channels.as_deref(),
            Some(
                [
                    ControlNotificationChannel::Event,
                    ControlNotificationChannel::Async,
                    ControlNotificationChannel::Intercom
                ]
                .as_slice()
            )
        );

        // chain.dynamicFanout.maxItems.
        assert_eq!(cfg.dynamic_fanout_max_items(), Some(250));

        // proactiveSkillSubagents object form.
        let proactive = cfg.proactive_skill_subagents.as_ref().expect("present");
        assert!(matches!(proactive, ProactiveSkillSubagents::Config(_)));
        if let ProactiveSkillSubagents::Config(c) = proactive {
            assert_eq!(c.enabled, Some(true));
            assert_eq!(c.min_references, Some(2));
            assert_eq!(c.preferred_agent.as_deref(), Some("scout"));
        }
        assert!(proactive.is_enabled());

        // worktreeSetupHook script-path string form.
        assert_eq!(
            cfg.worktree_setup_hook.as_deref(),
            Some(std::path::Path::new("./scripts/setup-worktree.mjs"))
        );
    }

    #[test]
    fn proactive_skill_subagents_parses_false_toggle_and_reports_disabled() {
        let cfg: SubagentExtensionConfig =
            serde_json::from_str(r#"{ "proactiveSkillSubagents": false }"#)
                .expect("deserialize false toggle");
        let proactive = cfg.proactive_skill_subagents.as_ref().expect("present");
        assert!(matches!(proactive, ProactiveSkillSubagents::Toggle(false)));
        assert!(!proactive.is_enabled());
    }

    #[test]
    fn nested_parallel_field_omission_falls_back_to_pi_defaults() {
        // An empty `parallel: {}` object still defers each omitted field to the pi default.
        let cfg: SubagentExtensionConfig =
            serde_json::from_str(r#"{ "parallel": { "concurrency": 9 } }"#).expect("deserialize");
        assert_eq!(cfg.parallel_concurrency(), 9);
        assert_eq!(cfg.parallel_max_tasks(), DEFAULT_PARALLEL_MAX_TASKS);
    }

    // -----------------------------------------------------------------------------------------
    // HookSpec (aliased as spawn::worktree::HookSpec)
    // -----------------------------------------------------------------------------------------

    #[test]
    fn hook_spec_round_trips_through_json() {
        let hook = HookSpec {
            command: PathBuf::from("/bin/true"),
            args: vec!["a".to_string(), "b".to_string()],
        };
        let json = serde_json::to_string(&hook).expect("serialize");
        let round_tripped: HookSpec = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(hook, round_tripped);
    }

    // -----------------------------------------------------------------------------------------
    // SubagentsSettingsView conversion
    // -----------------------------------------------------------------------------------------

    #[test]
    fn settings_view_from_subagent_settings_flattens_optional_bools_to_false_when_unset() {
        let settings = SubagentSettings::default();
        let view = SubagentsSettingsView::from_subagent_settings(&settings);
        assert!(!view.disable_builtins);
        assert!(!view.disable_thinking);
        assert!(view.default_model.is_none());
        assert!(view.agent_overrides.is_empty());
    }

    #[test]
    fn settings_view_from_subagent_settings_preserves_explicit_true_flags() {
        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert(
            "reviewer".to_string(),
            AgentOverrideConfig {
                model: OverrideField::Value("claude-opus".to_string()),
                ..Default::default()
            },
        );
        let settings = SubagentSettings {
            default_subagent_only_extensions: None,
            agent_scan_dirs: None,
            agent_exclude_dirs: None,
            model_scope: None,
            overrides,
            default_model: Some("claude-sonnet".to_string()),
            default_provider: None,
            default_thinking: None,
            default_extensions: None,
            disable_builtins: Some(true),
            disable_thinking: Some(true),
            max_thinking: None,
            warnings: Vec::new(),
        };
        let view = SubagentsSettingsView::from_subagent_settings(&settings);
        assert!(view.disable_builtins);
        assert!(view.disable_thinking);
        assert_eq!(view.default_model.as_deref(), Some("claude-sonnet"));
        assert_eq!(
            view.override_for("reviewer").map(|o| &o.model),
            Some(&OverrideField::Value("claude-opus".to_string()))
        );
        assert!(view.override_for("nonexistent").is_none());
    }

    // -----------------------------------------------------------------------------------------
    // resolve_field: the primitive precedence chain
    // -----------------------------------------------------------------------------------------

    #[test]
    fn resolve_field_tier1_inline_wins_over_all_lower_tiers() {
        let resolved = resolve_field(
            Some("inline"),
            Some("settings"),
            Some("config"),
            Some("frontmatter"),
            "hardcoded",
        );
        assert_eq!(resolved.value, "inline");
        assert_eq!(resolved.tier, ConfigTier::InlineCallOverride);
    }

    #[test]
    fn resolve_field_tier2_settings_wins_when_inline_absent() {
        let resolved = resolve_field(
            None,
            Some("settings"),
            Some("config"),
            Some("frontmatter"),
            "hardcoded",
        );
        assert_eq!(resolved.value, "settings");
        assert_eq!(resolved.tier, ConfigTier::Settings);
    }

    #[test]
    fn resolve_field_tier3_extension_config_wins_when_inline_and_settings_absent() {
        let resolved = resolve_field(None, None, Some("config"), Some("frontmatter"), "hardcoded");
        assert_eq!(resolved.value, "config");
        assert_eq!(resolved.tier, ConfigTier::ExtensionConfig);
    }

    #[test]
    fn resolve_field_tier4_agent_frontmatter_wins_when_only_it_and_hardcoded_remain() {
        let resolved = resolve_field(None, None, None, Some("frontmatter"), "hardcoded");
        assert_eq!(resolved.value, "frontmatter");
        assert_eq!(resolved.tier, ConfigTier::AgentFrontmatter);
    }

    #[test]
    fn resolve_field_tier5_hardcoded_default_wins_when_all_higher_tiers_absent() {
        let resolved = resolve_field::<&str>(None, None, None, None, "hardcoded");
        assert_eq!(resolved.value, "hardcoded");
        assert_eq!(resolved.tier, ConfigTier::HardcodedDefault);
    }

    // -----------------------------------------------------------------------------------------
    // Fixtures at each of the five tiers, overriding (and NOT overriding) correctly.
    //
    // Each fixture below builds a full `resolve_effective_config` call with exactly one tier
    // populated for the field under test (all higher tiers empty, matching what a real caller at
    // that tier alone would supply) and asserts both the resolved value AND its `ConfigTier`
    // provenance tag — proving the tier that "should" win did, not merely that some plausible
    // value came out.
    // -----------------------------------------------------------------------------------------

    fn extension_config_fixture() -> SubagentExtensionConfig {
        SubagentExtensionConfig {
            max_subagent_depth: 7,
            global_concurrency_limit: 99,
            parallel: Some(TopLevelParallelConfig {
                concurrency: Some(11),
                max_tasks: Some(33),
            }),
            ..SubagentExtensionConfig::default()
        }
    }

    fn frontmatter_fixture() -> AgentFrontmatterDefaults {
        AgentFrontmatterDefaults {
            model: Some("frontmatter-model".to_string()),
            max_subagent_depth: Some(3),
        }
    }

    fn settings_fixture_with_override(agent_name: &str) -> SubagentsSettingsView {
        let mut agent_overrides = HashMap::new();
        agent_overrides.insert(
            agent_name.to_string(),
            AgentOverrideConfig {
                model: OverrideField::Value("settings-override-model".to_string()),
                ..Default::default()
            },
        );
        SubagentsSettingsView {
            default_model: Some("settings-default-model".to_string()),
            agent_overrides,
            disable_builtins: false,
            disable_thinking: false,
        }
    }

    /// Tier 1 (inline call override) overrides every lower tier for `model`.
    #[test]
    fn fixture_tier1_inline_overrides_all_lower_tiers_for_model() {
        let inline = InlineConfigOverrides {
            model: Some("inline-model".to_string()),
            ..Default::default()
        };
        let settings = settings_fixture_with_override("reviewer");
        let ext_cfg = extension_config_fixture();
        let frontmatter = frontmatter_fixture();

        let resolved =
            resolve_effective_config(&inline, &settings, Some("reviewer"), &ext_cfg, &frontmatter);

        assert_eq!(resolved.model.value.as_deref(), Some("inline-model"));
        assert_eq!(resolved.model.tier, ConfigTier::InlineCallOverride);
    }

    /// Tier 2 (per-agent settings override) wins over config.json/frontmatter/hardcoded when tier
    /// 1 is absent, for `model`. `max_subagent_depth` has NO settings-override tier (Tier 7: pi has
    /// no per-agent `maxSubagentDepth` override), so it falls through tier 2 to config.json (tier 3).
    #[test]
    fn fixture_tier2_settings_agent_override_wins_when_inline_absent() {
        let inline = InlineConfigOverrides::default();
        let settings = settings_fixture_with_override("reviewer");
        let ext_cfg = extension_config_fixture();
        let frontmatter = frontmatter_fixture();

        let resolved =
            resolve_effective_config(&inline, &settings, Some("reviewer"), &ext_cfg, &frontmatter);

        assert_eq!(
            resolved.model.value.as_deref(),
            Some("settings-override-model")
        );
        assert_eq!(resolved.model.tier, ConfigTier::Settings);

        // The settings tier no longer supplies a per-agent max depth; it resolves from config.json
        // (`extension_config_fixture` sets `max_subagent_depth: 7`), NOT the settings tier.
        assert_eq!(resolved.max_subagent_depth.value, 7);
        assert_eq!(
            resolved.max_subagent_depth.tier,
            ConfigTier::ExtensionConfig
        );
    }

    /// Tier 2 falls back to the FLAT `subagents.defaultModel` (not the per-agent override) when
    /// resolving for an agent with no override entry of its own.
    #[test]
    fn fixture_tier2_settings_flat_default_used_when_agent_has_no_override_entry() {
        let inline = InlineConfigOverrides::default();
        let settings = settings_fixture_with_override("reviewer"); // override keyed to "reviewer" only
        let ext_cfg = extension_config_fixture();
        let frontmatter = frontmatter_fixture();

        let resolved = resolve_effective_config(
            &inline,
            &settings,
            Some("someone-else"), // no override entry for this name
            &ext_cfg,
            &frontmatter,
        );

        assert_eq!(
            resolved.model.value.as_deref(),
            Some("settings-default-model")
        );
        assert_eq!(resolved.model.tier, ConfigTier::Settings);
    }

    /// Tier 2 is skipped entirely (falls through to tier 3/4/5) when NO agent name is in scope
    /// and settings carries no flat default either.
    #[test]
    fn fixture_tier2_settings_skipped_when_no_agent_name_and_no_flat_default() {
        let inline = InlineConfigOverrides::default();
        let settings = SubagentsSettingsView::default(); // no default_model, no overrides at all
        let ext_cfg = extension_config_fixture();
        let frontmatter = frontmatter_fixture();

        let resolved = resolve_effective_config(&inline, &settings, None, &ext_cfg, &frontmatter);

        // Falls through past tier1/tier2 (both empty), tier3 (config.json has no model field at
        // all by construction), straight to tier4 (agent frontmatter).
        assert_eq!(resolved.model.value.as_deref(), Some("frontmatter-model"));
        assert_eq!(resolved.model.tier, ConfigTier::AgentFrontmatter);
    }

    /// Tier 3 (`config.json`) wins over tier 4 (frontmatter) and tier 5 (hardcoded) for
    /// `max_subagent_depth` when tiers 1/2 are absent.
    #[test]
    fn fixture_tier3_extension_config_wins_over_frontmatter_and_hardcoded() {
        let inline = InlineConfigOverrides::default();
        let settings = SubagentsSettingsView::default();
        let ext_cfg = extension_config_fixture(); // max_subagent_depth: 7
        let frontmatter = frontmatter_fixture(); // max_subagent_depth: Some(3)

        let resolved = resolve_effective_config(&inline, &settings, None, &ext_cfg, &frontmatter);

        assert_eq!(resolved.max_subagent_depth.value, 7);
        assert_eq!(
            resolved.max_subagent_depth.tier,
            ConfigTier::ExtensionConfig
        );

        // Fields with no settings/frontmatter concept at all (concurrency knobs) resolve straight
        // from config.json too, at the same tier.
        assert_eq!(resolved.global_concurrency_limit.value, 99);
        assert_eq!(
            resolved.global_concurrency_limit.tier,
            ConfigTier::ExtensionConfig
        );
        assert_eq!(resolved.parallel_concurrency.value, 11);
        assert_eq!(resolved.parallel_max_tasks.value, 33);
    }

    /// Tier 4 (agent frontmatter) wins over tier 5 (hardcoded default) for `max_subagent_depth`
    /// when tiers 1/2/3 are all absent (a caller that deliberately omits its own config.json
    /// value, e.g. by constructing `SubagentExtensionConfig::default()` -- which for this field
    /// specifically also has a value, so this fixture uses `model`, which config.json never
    /// supplies, to isolate tier 4 cleanly).
    #[test]
    fn fixture_tier4_agent_frontmatter_wins_over_hardcoded_for_model() {
        let inline = InlineConfigOverrides::default();
        let settings = SubagentsSettingsView::default();
        let ext_cfg = SubagentExtensionConfig::default(); // no model field to contribute at tier 3
        let frontmatter = frontmatter_fixture(); // model: Some("frontmatter-model")

        let resolved = resolve_effective_config(&inline, &settings, None, &ext_cfg, &frontmatter);

        assert_eq!(resolved.model.value.as_deref(), Some("frontmatter-model"));
        assert_eq!(resolved.model.tier, ConfigTier::AgentFrontmatter);
    }

    /// Tier 5 (hardcoded default) is reached ONLY when every higher tier is genuinely silent —
    /// the ultimate fallback, never accidentally shadowed by an empty-but-`Some` value at a
    /// higher tier.
    #[test]
    fn fixture_tier5_hardcoded_default_reached_when_every_higher_tier_absent() {
        let inline = InlineConfigOverrides::default();
        let settings = SubagentsSettingsView::default();
        let ext_cfg = SubagentExtensionConfig::default();
        let frontmatter = AgentFrontmatterDefaults::default(); // nothing set

        let resolved = resolve_effective_config(&inline, &settings, None, &ext_cfg, &frontmatter);

        assert!(resolved.model.value.is_none());
        assert_eq!(resolved.model.tier, ConfigTier::HardcodedDefault);

        assert_eq!(
            resolved.max_subagent_depth.value,
            SubagentExtensionConfig::default().max_subagent_depth
        );
        assert_eq!(
            resolved.max_subagent_depth.tier,
            ConfigTier::ExtensionConfig,
            "config.json's own Default still supplies a concrete tier-3 value ahead of tier 5"
        );
    }

    /// End-to-end: a single resolution call where EACH field independently lands on a different
    /// tier, proving the five-tier walk composes correctly across an entire config rather than
    /// only in isolated single-field tests.
    #[test]
    fn fixture_mixed_fields_each_resolve_from_their_own_correct_tier() {
        let inline = InlineConfigOverrides {
            // tier 1 only for this one field
            global_concurrency_limit: Some(500),
            ..Default::default()
        };
        // tier 2 only supplies a flat default model (no per-agent override, no agent name passed)
        let settings = SubagentsSettingsView {
            default_model: Some("settings-model".to_string()),
            ..Default::default()
        };
        // tier 3 supplies max_subagent_depth and parallel_concurrency
        let ext_cfg = SubagentExtensionConfig {
            max_subagent_depth: 9,
            parallel: Some(TopLevelParallelConfig {
                concurrency: Some(6),
                max_tasks: None,
            }),
            ..SubagentExtensionConfig::default()
        };
        // tier 4 has nothing relevant left to contribute uniquely (model already won by tier 2)
        let frontmatter = AgentFrontmatterDefaults::default();

        let resolved = resolve_effective_config(&inline, &settings, None, &ext_cfg, &frontmatter);

        assert_eq!(resolved.global_concurrency_limit.value, 500);
        assert_eq!(
            resolved.global_concurrency_limit.tier,
            ConfigTier::InlineCallOverride
        );

        assert_eq!(resolved.model.value.as_deref(), Some("settings-model"));
        assert_eq!(resolved.model.tier, ConfigTier::Settings);

        assert_eq!(resolved.max_subagent_depth.value, 9);
        assert_eq!(
            resolved.max_subagent_depth.tier,
            ConfigTier::ExtensionConfig
        );

        assert_eq!(resolved.parallel_concurrency.value, 6);
        assert_eq!(
            resolved.parallel_concurrency.tier,
            ConfigTier::ExtensionConfig
        );

        // parallel_max_tasks: nothing supplied at tiers 1-3 beyond config.json's own struct
        // Default (8), tier 4 has no concept of this field at all -> lands at tier 3 anyway,
        // since `SubagentExtensionConfig::default()` always supplies a concrete value.
        assert_eq!(resolved.parallel_max_tasks.value, 8);
        assert_eq!(
            resolved.parallel_max_tasks.tier,
            ConfigTier::ExtensionConfig
        );
    }

    // ---- SUBA-152: `config.disabledFeatures` ----

    /// SUBA-152 — the key is GENUINE CONFIG now, and the three lists that describe the config
    /// surface have to agree about that.
    ///
    /// Before this port `config_warnings` reported `unknown key 'disabledFeatures' (ignored)` —
    /// the generic TYPO wording, which said nothing about the key being a real upstream feature
    /// this port lacked. The row's fix is not to reword that warning but to make it go away: the
    /// census reads the struct's own serde field list
    /// ([`crate::discovery::key_census::struct_fields`]), so a field named `disabled_features`
    /// under `rename_all = "camelCase"` is enough to retire it. This asserts that end state
    /// explicitly, because "the warning is gone" is the observable half of the port.
    ///
    /// Mutation killed: renaming the field (the census reports the key as unknown again, which is
    /// the state the row was filed against); adding the key to [`UNPORTED_CONFIG_KEYS`] (the
    /// operator is then told a key that WORKS "has no effect"); dropping
    /// `disabledFeatures` from [`FAIL_CLOSED_CONFIG_KEYS`].
    #[test]
    fn a_declared_disabled_features_key_is_config_rather_than_an_unknown_key() {
        let raw = serde_json::json!({"disabledFeatures": ["watchdog", "gates"]});

        // (1) read by the typed parse, as the named enum rather than strings.
        let parsed: SubagentExtensionConfig =
            serde_json::from_value(raw.clone()).expect("a valid list parses");
        assert_eq!(
            parsed.disabled_features.as_deref(),
            Some(
                &[
                    crate::disabled_features::SubagentFeature::Watchdog,
                    crate::disabled_features::SubagentFeature::Gates,
                ][..]
            )
        );

        // (2) no longer censused as unknown — and not as unported either.
        assert!(
            SubagentExtensionConfig::config_warnings(&raw).is_empty(),
            "a ported key must not warn: {:?}",
            SubagentExtensionConfig::config_warnings(&raw)
        );
        assert!(
            !UNPORTED_CONFIG_KEYS
                .iter()
                .any(|(key, _)| *key == "disabledFeatures"),
            "a key with a reader must not be advertised as unported"
        );
        // The deliberate pre-port listing on the fail-closed set is still correct now the field
        // is real: a declared policy must not be replaced by the built-in defaults.
        assert!(FAIL_CLOSED_CONFIG_KEYS.contains(&"disabledFeatures"));

        // (3) validated, with upstream's own sentence, through the aggregate the loader calls —
        // and at upstream's own position in that chain, AFTER `authorityPolicy` and BEFORE
        // `artifactConfig` (`extension/config.ts:182,185,187` @v0.75.0).
        assert_eq!(SubagentExtensionConfig::validate_raw_config(&raw), Ok(()));
        assert_eq!(
            SubagentExtensionConfig::validate_raw_config(
                &serde_json::json!({"disabledFeatures": "watchdog"})
            ),
            Err("config.disabledFeatures must be an array of feature names".to_string())
        );
        assert_eq!(
            SubagentExtensionConfig::validate_raw_config(&serde_json::json!({
                "authorityPolicy": {"stopRuns": "allow"},
                "disabledFeatures": "watchdog",
            }))
            .expect_err("both are invalid"),
            SubagentExtensionConfig::validate_authority_policy(&serde_json::json!({
                "authorityPolicy": {"stopRuns": "allow"},
            }))
            .expect_err("the authority policy is invalid"),
            "`authorityPolicy` is reported first, as upstream's order does"
        );
        assert_eq!(
            SubagentExtensionConfig::validate_raw_config(&serde_json::json!({
                "disabledFeatures": "watchdog",
                "artifactConfig": {"cleanupDays": -1},
            })),
            Err("config.disabledFeatures must be an array of feature names".to_string()),
            "`disabledFeatures` is reported before `artifactConfig`, as upstream's order does"
        );

        // An absent key is the common case: no warning, no failure, and a surface that gates
        // nothing beyond whatever `scheduledRuns` says.
        let quiet = serde_json::json!({});
        assert_eq!(SubagentExtensionConfig::validate_raw_config(&quiet), Ok(()));
        assert!(SubagentExtensionConfig::config_warnings(&quiet).is_empty());
    }

    /// SUBA-152 — [`SubagentExtensionConfig::disabled_feature_surface`] is the one production
    /// resolver, and it reads the scheduled-runs switch through
    /// [`SubagentExtensionConfig::scheduled_runs_enabled`] rather than re-deriving the tri-state.
    ///
    /// Mutation killed: inverting the polarity at the call site (`enabled == Some(false)` written
    /// as `enabled != Some(false)`, or `Some(true)` compared instead of `Some(false)`) — the
    /// all-defaults config then disables the nine `schedule.*` verbs, and a config that really
    /// did set `enabled: false` stops disabling them.
    #[test]
    fn the_config_resolves_its_own_disabled_feature_surface_through_the_tristate_accessor() {
        use crate::disabled_features::{SubagentFeature, SubagentSurfaceFeature};

        // The all-defaults config disables NOTHING — the absent `scheduledRuns` key enables
        // schedules, which is the polarity `scheduled_runs_enabled` exists to protect.
        let defaults = SubagentExtensionConfig::default();
        assert!(defaults.scheduled_runs_enabled());
        assert!(defaults.disabled_feature_surface().is_empty());

        // An explicit `enabled: true` is the same.
        let enabled = SubagentExtensionConfig {
            scheduled_runs: Some(ScheduledRunsConfig {
                enabled: Some(true),
                ..ScheduledRunsConfig::default()
            }),
            ..SubagentExtensionConfig::default()
        };
        assert!(enabled.disabled_feature_surface().is_empty());

        // Only the literal `false` folds the synthetic `schedules` group in, appended after the
        // operator's own groups.
        let config = SubagentExtensionConfig {
            disabled_features: Some(vec![SubagentFeature::Panes]),
            scheduled_runs: Some(ScheduledRunsConfig {
                enabled: Some(false),
                ..ScheduledRunsConfig::default()
            }),
            ..SubagentExtensionConfig::default()
        };
        let surface = config.disabled_feature_surface();
        assert_eq!(
            surface.features(),
            [
                SubagentSurfaceFeature::Feature(SubagentFeature::Panes),
                SubagentSurfaceFeature::Schedules,
            ]
        );
        assert_eq!(
            surface
                .actions()
                .get("inspector.open")
                .map(|f| f.disabled_by()),
            Some(r#"disabledFeatures "panes""#.to_string())
        );
        assert_eq!(
            surface
                .actions()
                .get("schedule.run-due")
                .map(|f| f.disabled_by()),
            Some("scheduledRuns.enabled=false".to_string())
        );
    }

    // ---- SUBA-166: `FAIL_CLOSED_CONFIG_KEYS` ----

    /// SUBA-166 — the fail-closed list is upstream's twelve keys (eleven at v0.75.0; SUBA-178
    /// added `runnerLaunchers`), in upstream's order (`extension/config.ts:17` @ad11b7ab), and the disposition reports every one a bad file
    /// declares.
    ///
    /// Mutation killed: dropping any key from [`FAIL_CLOSED_CONFIG_KEYS`] — the per-key loop then
    /// reports `DefaultWithWarning` for it, which is the fail-open this row exists to close.
    #[test]
    fn every_fail_closed_config_key_forces_a_refusal() {
        assert_eq!(
            FAIL_CLOSED_CONFIG_KEYS,
            [
                "worktreeProvider",
                "worktreeBranchPrefix",
                "modelResponseAliases",
                "modelExclusions",
                "checkpointBeforeDeadlineMs",
                "disabledFeatures",
                "scheduledRuns",
                "toolActivation",
                "authorityPolicy",
                "permissions",
                "toolBudget",
                // SUBA-178 — `e4b52b4b` (#2720), `config.ts:17` @ad11b7ab.
                "runnerLaunchers",
            ],
            "pi FAIL_CLOSED_CONFIG_KEYS, in pi's own order"
        );

        for key in FAIL_CLOSED_CONFIG_KEYS {
            let mut object = serde_json::Map::new();
            // An explicit `null` — upstream's `Object.hasOwn` sees a declared key whatever the
            // value is, and the value is already part of a file that failed validation.
            object.insert(key.to_string(), serde_json::Value::Null);
            let raw = serde_json::Value::Object(object);
            assert_eq!(
                SubagentExtensionConfig::invalid_config_disposition(&raw),
                InvalidConfigDisposition::Refuse(vec![key]),
                "'{key}' must force a refusal; an explicit null is still a declaration"
            );
        }

        // Several at once, reported in the list's order rather than the file's.
        assert_eq!(
            SubagentExtensionConfig::invalid_config_disposition(&serde_json::json!({
                "permissions": {}, "authorityPolicy": {}, "artifactDir": "nowhere"
            })),
            InvalidConfigDisposition::Refuse(vec!["authorityPolicy", "permissions"])
        );
    }

    /// SUBA-166 — a file that declares none of the eleven keys, and a file that is not a JSON
    /// object at all, keep the loader's warn-and-default convention: upstream's fail-closed test
    /// runs only after the re-read parses to a non-array object (`extension/config.ts:234`).
    ///
    /// Mutation killed: returning `Refuse` unconditionally, or treating a non-object as a refusal.
    #[test]
    fn a_config_declaring_no_policy_key_defaults_with_a_warning() {
        for raw in [
            serde_json::json!({"artifactDir": "nowhere", "maxSubagentDepth": 5}),
            serde_json::json!({}),
            serde_json::json!(["worktreeProvider"]),
            serde_json::json!("worktreeProvider"),
            serde_json::Value::Null,
        ] {
            assert_eq!(
                SubagentExtensionConfig::invalid_config_disposition(&raw),
                InvalidConfigDisposition::DefaultWithWarning,
                "no fail-closed key is declared by {raw}"
            );
        }
    }

    // ---- SUBA-119: `config.modelResponseAliases` ----

    /// SUBA-119 — the operator surface. `modelResponseAliases` is the ONLY escape from
    /// `format_subagent_model_verification_error`'s hard run failure, and the failure text tells the
    /// operator to declare it in `config.json`. Three things therefore have to hold at once, and
    /// the row was refused because none of them did:
    ///
    /// 1. the key is PARSED into a typed map, so the declaration has somewhere to land;
    /// 2. the key no longer censuses as UNPORTED — before this, following the error message's own
    ///    instruction produced `'modelResponseAliases' is not supported by this port …; it has no
    ///    effect` and the run kept failing;
    /// 3. a malformed map is REFUSED at load (upstream's `validateModelResponseAliases`,
    ///    `extension/config.ts:176`) rather than dropped, because a dropped map is indistinguishable
    ///    from no declaration at all.
    #[test]
    fn the_model_response_aliases_key_is_parsed_censused_and_validated() {
        let raw = serde_json::json!({
            "modelResponseAliases": {
                "prov/model": ["other/model", "third/model:high"],
                "vendor/family/leaf": []
            }
        });

        // (1) parsed.
        let cfg: SubagentExtensionConfig =
            serde_json::from_value(raw.clone()).expect("the key is typed");
        let aliases = cfg
            .model_response_aliases
            .as_ref()
            .expect("the declaration lands on the config");
        assert_eq!(
            aliases.get("prov/model").map(Vec::as_slice),
            Some(&["other/model".to_string(), "third/model:high".to_string()][..])
        );
        assert_eq!(aliases.get("vendor/family/leaf").map(Vec::len), Some(0));

        // (2) not censused as unported, and not as unknown either.
        assert!(
            SubagentExtensionConfig::config_warnings(&raw).is_empty(),
            "{:?}",
            SubagentExtensionConfig::config_warnings(&raw)
        );
        assert!(
            !UNPORTED_CONFIG_KEYS
                .iter()
                .any(|(key, _)| *key == "modelResponseAliases"),
            "a key with a reader must not be advertised as unported"
        );

        // (3) validated, with upstream's own message, through the aggregate the loader calls.
        assert_eq!(SubagentExtensionConfig::validate_raw_config(&raw), Ok(()));
        let bad = serde_json::json!({ "modelResponseAliases": { "nomodel": ["other/model"] } });
        assert_eq!(
            SubagentExtensionConfig::validate_raw_config(&bad),
            Err(
                "config.modelResponseAliases key \"nomodel\" must be a non-empty provider/model ID"
                    .to_string()
            )
        );
        let not_object = serde_json::json!({ "modelResponseAliases": ["prov/model"] });
        assert_eq!(
            SubagentExtensionConfig::validate_raw_config(&not_object),
            Err("config.modelResponseAliases must be a JSON object".to_string())
        );

        // An absent key is the common case and must not warn or fail.
        let quiet = serde_json::json!({});
        assert_eq!(SubagentExtensionConfig::validate_raw_config(&quiet), Ok(()));
        assert_eq!(
            SubagentExtensionConfig::default().model_response_aliases,
            None
        );
    }

    /// SUBA-128 — `checkpointBeforeDeadlineMs` has a reader: it is typed onto the config, no longer
    /// censused as unported, and validated with upstream's own sentence
    /// (`extension/config.ts:145-151` @v0.71.0) through the aggregate the loader calls.
    #[test]
    fn checkpoint_before_deadline_ms_is_read_and_validated() {
        let raw = serde_json::json!({ "checkpointBeforeDeadlineMs": 5_000 });
        let cfg: SubagentExtensionConfig = serde_json::from_value(raw.clone()).expect("parses");
        assert_eq!(cfg.checkpoint_before_deadline_ms(), Some(5_000));
        assert_eq!(
            SubagentExtensionConfig::default().checkpoint_before_deadline_ms(),
            None
        );
        assert!(
            SubagentExtensionConfig::config_warnings(&raw).is_empty(),
            "{:?}",
            SubagentExtensionConfig::config_warnings(&raw)
        );
        assert_eq!(SubagentExtensionConfig::validate_raw_config(&raw), Ok(()));
        assert_eq!(
            SubagentExtensionConfig::validate_raw_config(&serde_json::json!({
                "checkpointBeforeDeadlineMs": 2_147_483_647_u64
            })),
            Ok(())
        );
        for bad in [
            serde_json::json!(0),
            serde_json::json!(-5),
            serde_json::json!(1.5),
            serde_json::json!("5000"),
            serde_json::json!(2_147_483_648_u64),
        ] {
            let raw = serde_json::json!({ "checkpointBeforeDeadlineMs": bad });
            assert_eq!(
                SubagentExtensionConfig::validate_raw_config(&raw),
                Err(
                    "config.checkpointBeforeDeadlineMs must be a positive integer no larger than 2147483647"
                        .to_string()
                ),
                "{raw}"
            );
            // Held raw, so a bad value never takes the rest of the config down with it.
            let cfg: SubagentExtensionConfig = serde_json::from_value(raw).expect("parses");
            assert_eq!(cfg.checkpoint_before_deadline_ms(), None);
        }
    }
}
