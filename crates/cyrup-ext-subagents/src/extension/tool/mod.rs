//! The `subagent` [`Tool`] itself: its construction and its [`cyrup_core::Tool`] impl.

pub(crate) mod lane_actions;
pub(crate) mod mission;
pub(crate) mod params;
/// VL-S13 — the `refine`/`refine.show`/`refine.rollback` arm and its proposal-child launch.
pub(crate) mod refinement;
pub(crate) mod routing;
pub(crate) mod schema;
pub(crate) mod task_items;
pub(crate) mod text;
/// SUBA-150 — the `workflow` field's classification and the two parameters v0.74.0 removed.
pub(crate) mod workflow_field;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use cyrup_core::{CancelToken, Tool, ToolCallId, ToolError, ToolResult, ToolUpdateSink};

use crate::error::SubagentError;
use crate::extension::TOOL_NAME;
use crate::extension::executor::SubagentExecutor;
use crate::extension::tool::mission::{
    attach_mission_to_tool_outcome, duplicate_subagent_call_text,
    prepare_mission_binding_for_dispatch,
};
use crate::extension::tool::params::{
    SubagentToolParams, normalize_public_subagent_execution, resolve_execution_agent_scope,
    validate_execution_acceptance,
};
use crate::extension::tool::schema::{subagent_tool_parameters, subagent_tool_parameters_for};
use crate::extension::tool::task_items::count_requested_subagent_spawns;
use crate::extension::tool::text::{
    CHILD_SAFE_SUBAGENT_TOOL_DESCRIPTION, SUBAGENT_TOOL_DESCRIPTION,
};
use crate::spawn::depth::resolve_effective_depth;
use crate::spawn::parallel::DispatchGuard;

/// The `subagent` LLM-facing tool (R-SA-128). Dispatches over pi's full discriminated-union
/// parameter surface (C8): a present `action` routes to a management/control action, `tasks[]` to
/// top-level PARALLEL, `chain[]` to CHAIN, and the bare `{agent, task?}` shape to SINGLE — the SAME
/// [`SubagentExecutor`] `execute_command`'s slash-command dispatch uses (R-SA-130). All four
/// families are wired end-to-end: the SINGLE shape and read-only `doctor` (T0.5), the
/// management CRUD (`list`/`get`/`models`/`create`/`update`/`delete`, C3) and background-control
/// actions (`status`/`interrupt`/`resume`/`append-step`, C5) via [`Self::route_action`], and the
/// tool-driven PARALLEL/CHAIN routing via [`Self::route_parallel_mode`]/[`Self::route_chain_mode`]
/// (P1) — each resolving the REAL named persona (T0.1/C13) over real child processes, never a stub.
///
/// `cwd` is captured at CONSTRUCTION time (mirroring `cyrup_tools::tools::bash::BashTool::new`'s
/// established codebase convention: `cyrup_core::Tool::execute`'s signature carries no `HostCtx`,
/// so every built-in tool that needs the session's working directory captures it once, at
/// registration time, rather than re-deriving it from process-global state on every call).
pub struct SubagentTool {
    executor: Arc<SubagentExecutor>,
    cwd: PathBuf,
    parameters: serde_json::Value,
    /// The mode-specific tool description (T6, pi `fanout-child.ts:159-163` @v0.34.0; `:177-181` at
    /// v0.43.0): the root orchestrator
    /// advertises [`SUBAGENT_TOOL_DESCRIPTION`]; a fanout child advertises
    /// [`CHILD_SAFE_SUBAGENT_TOOL_DESCRIPTION`] instead, so the model inside a restricted child is
    /// told up front which management actions are blocked rather than only discovering the block via
    /// a runtime [`ToolError`].
    ///
    /// SUBA-025 — OWNED rather than `&'static str` since the description became RESOLVED: with
    /// `toolDescriptionMode: "custom"` its bytes come off disk at registration
    /// ([`crate::registration::tool_description::build_subagent_tool_description`]), so there is no
    /// static to borrow. The two built-in arms still hand over a `&'static str`; only the custom
    /// arm allocates, and only once per registration.
    description: String,
    /// Whether the mutating management actions (`create`/`update`/`delete`) are permitted (T6). The
    /// root orchestrator tool sets this `true`; a fanout-child's restricted tool sets it `false`, so
    /// a child can list/get/delegate but cannot rewrite the parent's agent config on disk (pi
    /// `fanout-child.ts` `allowMutatingManagementActions: false`).
    allow_mutating_management: bool,
    /// R-SA-069 single-dispatch guard (pi `state.subagentInProgress`,
    /// `subagent-executor.ts:5327-5348` `executeWithSingleDispatchGuard`): rejects a second
    /// FOREGROUND subagent call arriving while one is still in flight from this tool instance,
    /// WITHOUT affecting the intentional parallel-mode fan-out that happens *inside* one accepted
    /// dispatch. Two call shapes bypass this guard entirely, matching pi's two early returns
    /// before the flag check: `action` calls (management/control, pi's `if (params.action) return
    /// execute(...)`) and effectively-async dispatches ([`SubagentToolParams::is_background`],
    /// pi's `if (!runsForeground) return execute(...)` — SCOPE_18): a detached launch returns
    /// almost immediately, and pi never serialized it.
    dispatch_guard: DispatchGuard,
    /// The orchestrator's watchdog runtime (pi `deps.watchdog`, `subagent-executor.ts:300`), which
    /// the four `watchdog.*` actions read and write (`:4432`). `None` for a tool built outside the
    /// extension (this crate's own unit tests), where those actions then report
    /// `Subagent watchdog runtime is unavailable.` exactly as upstream's `!runtime` branch does.
    watchdog: Option<Arc<crate::watchdog::runtime::MainWatchdogRuntime>>,
}
impl SubagentTool {
    /// SUBA-178 — pi's `selectedAgents` (`subagent-executor.ts:7524-7528` @ad11b7ab): the single
    /// `agent`, every `tasks[].agent`, or every `chain` step's agents (`getStepAgents`: a static
    /// `parallel[]`'s agents, a dynamic step's template agent, else the step's own), resolved
    /// through discovery. Empty unless exactly one of those three modes is selected (a workflow
    /// script or an invalid mode keeps its own error), and an agent that does not resolve is
    /// skipped here: the mode arm reports it.
    fn launcher_selected_agents(
        &self,
        parsed: &SubagentToolParams,
        cwd: &std::path::Path,
        roots: &crate::paths::Roots,
    ) -> Vec<crate::discovery::types::AgentDefinition> {
        let has_workflow = parsed
            .workflow_script
            .as_ref()
            .is_some_and(|s| !s.trim().is_empty());
        let chain = parsed.chain.as_ref().filter(|c| !c.is_empty());
        let tasks = parsed.tasks.as_ref().filter(|t| !t.is_empty());
        let names: Vec<String> = match (has_workflow, chain, tasks, parsed.agent.as_deref()) {
            (false, Some(chain), None, _) => chain
                .iter()
                .flat_map(|step| match step.get("parallel") {
                    Some(serde_json::Value::Array(items)) => items
                        .iter()
                        .filter_map(|item| item.get("agent").and_then(serde_json::Value::as_str))
                        .map(str::to_string)
                        .collect::<Vec<_>>(),
                    Some(template @ serde_json::Value::Object(_)) => template
                        .get("agent")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                        .into_iter()
                        .collect(),
                    _ => step
                        .get("agent")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                        .into_iter()
                        .collect(),
                })
                .collect(),
            (false, None, Some(tasks), _) => tasks
                .iter()
                .filter_map(|task| task.get("agent").and_then(serde_json::Value::as_str))
                .map(str::to_string)
                .collect(),
            (false, None, None, Some(agent)) => vec![agent.to_string()],
            _ => Vec::new(),
        };
        let scope = resolve_execution_agent_scope(parsed.agent_scope.as_deref());
        names
            .iter()
            .filter_map(|name| self.executor.resolve_agent(cwd, name, scope, roots).ok())
            .collect()
    }

    #[must_use]
    pub(crate) fn new(executor: Arc<SubagentExecutor>, cwd: PathBuf) -> Self {
        Self {
            executor,
            cwd,
            parameters: subagent_tool_parameters(),
            description: SUBAGENT_TOOL_DESCRIPTION.to_string(),
            allow_mutating_management: true,
            dispatch_guard: DispatchGuard::new(),
            watchdog: None,
        }
    }

    /// SUBA-025 — override the advertised description with the RESOLVED one (pi
    /// `description: buildSubagentToolDescription(config)`, `extension/index.ts:458` @v0.34.0 /
    /// `:540` @v0.43.0).
    ///
    /// A builder rather than a `new` parameter because resolution needs the extension's loaded
    /// config, which only [`cyrup_ext::NativeExtension::init`] has — every other construction site (this
    /// crate's own tests, [`crate::extension::SubagentsExtension::subagent_tool`]) keeps pi's `full` default, which
    /// is exactly what `buildSubagentToolDescription({})` returns.
    #[must_use]
    pub(crate) fn with_description(mut self, description: String) -> Self {
        self.description = description;
        self
    }

    /// SUBA-151 — narrow the advertised parameter set to what `config.disabledFeatures` leaves
    /// enabled (pi `const parameters = createSubagentParamsSchema(disabledFeatures);`,
    /// `extension/index.ts:717` @v0.75.0, and the same call in the fanout child at
    /// `extension/fanout-child.ts:219`).
    ///
    /// A builder rather than a `new` parameter for [`Self::with_description`]'s reason, which
    /// applies identically: resolving the surface needs the extension's LOADED config
    /// ([`crate::registration::SubagentExtensionConfig::disabled_feature_surface`]), which only
    /// [`cyrup_ext::NativeExtension::init`] has. Every other construction site — this crate's own
    /// tests, [`crate::extension::SubagentsExtension::subagent_tool`] — keeps the full schema,
    /// which is exactly what `createSubagentParamsSchema(undefined)` returns.
    ///
    /// Applied in BOTH registration modes, because upstream applies it in both: the fanout child
    /// calls `createSubagentParamsSchema` itself rather than inheriting the parent's object, so a
    /// child must not re-advertise a parameter the operator disabled for the session.
    #[must_use]
    pub(crate) fn with_disabled_features(
        mut self,
        surface: &crate::disabled_features::DisabledFeatureSurface,
    ) -> Self {
        self.parameters = subagent_tool_parameters_for(surface);
        self
    }

    /// Bind the orchestrator's watchdog runtime (pi hands it to the executor as `deps.watchdog`,
    /// `extension/index.ts:438`). Without it the `watchdog.*` actions are inert.
    #[must_use]
    pub(crate) fn with_watchdog(
        mut self,
        watchdog: Arc<crate::watchdog::runtime::MainWatchdogRuntime>,
    ) -> Self {
        self.watchdog = Some(watchdog);
        self
    }

    /// The restricted child-safe tool (T6, pi `fanout-child.ts`): identical to [`SubagentTool::new`]
    /// except the agent-config mutation actions (`create`/`update`/`delete`) are blocked, and the
    /// advertised description is pi's exact 3-line child-safe text
    /// (`extension/fanout-child.ts:177-181` @v0.43.0) instead of the full orchestrator prompt.
    #[must_use]
    pub(crate) fn new_child_safe(executor: Arc<SubagentExecutor>, cwd: PathBuf) -> Self {
        Self {
            allow_mutating_management: false,
            description: CHILD_SAFE_SUBAGENT_TOOL_DESCRIPTION.to_string(),
            ..Self::new(executor, cwd)
        }
    }

    /// The executor this tool dispatches through.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn executor(&self) -> &Arc<SubagentExecutor> {
        &self.executor
    }
}

#[async_trait]
impl Tool for SubagentTool {
    fn name(&self) -> &str {
        TOOL_NAME
    }

    fn parameters(&self) -> &serde_json::Value {
        &self.parameters
    }

    fn description(&self) -> &str {
        &self.description
    }

    /// pi `label: "Subagent"` (`pi-subagents/src/extension/index.ts:598`, and the identical
    /// child-safe variant at `src/extension/fanout-child.ts:177`).
    ///
    /// Not optional in practice: `Tool::label`'s default is `None`
    /// (`cyrup-core/src/tool.rs:103-106`) and the transcript's tool-row renderer falls back to
    /// `name()` when it gets one, so omitting this made the row read `subagent` rather than
    /// "Subagent". Every sibling tool in this crate already overrides it — [`crate::extension::WaitTool`],
    /// `SubagentSupervisorTool`, `StructuredOutputTool` — which is precisely why the omission was
    /// invisible sitting next to them.
    fn label(&self) -> Option<&str> {
        Some("Subagent")
    }

    async fn execute(
        &self,
        call_id: ToolCallId,
        params: serde_json::Value,
        cancel: CancelToken,
        on_update: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let sink = self.executor.host_services();
        let sink = sink.and_then(|services| services.child_agents());
        let shown = crate::exec::shown::Shown::new(sink, call_id.as_str());
        // Boxed, because it is large and most of the frame of everything above it.
        let work = Box::pin(self.execute_shown(call_id, params, cancel, on_update));
        crate::exec::shown::Shown::scope(shown, work).await
    }
}

impl SubagentTool {
    /// [`Tool::execute`], within [`crate::exec::shown::Shown::scope`].
    async fn execute_shown(
        &self,
        call_id: ToolCallId,
        params: serde_json::Value,
        cancel: CancelToken,
        on_update: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        // WORKFLOW_2 / WORKFLOW_1 §6.3 — refuse a nested `workflowScript` at the boundary that
        // actually leaks. `runs.run` already refuses one in the guest (`prelude.js:186` in
        // `cyrup-workflow-runtime`), but a CHILD AGENT calling this tool with a `workflowScript`
        // never goes through `runs.run`.
        //
        // It must run BEFORE `from_value`: `SubagentToolParams` carries neither
        // `workflowScriptPath`, nor `workflow`, nor the marker key, so a post-parse check cannot
        // see two of `refuse_nested_workflow`'s three `starts_a_script` disjuncts.
        //
        // The marker reaches this PROCESS through the child's environment, not through the request
        // — a model-authored tool call cannot carry it. Stamping it onto the request map from the
        // env is what lets `refuse_nested_workflow`'s two-conjunct check apply UNCHANGED, and it is
        // the half of §6.3 that WORKFLOW_1 left unwired: the only other producer of the marker is
        // the engine itself (`engine.rs:1905`), i.e. in-process, so the refusal could never fire on
        // a model-authored request. Reading `std::env::var_os` is fine here — `clippy.toml` bans
        // `set_var`/`remove_var` only.
        let mut request = params;
        if std::env::var_os(crate::extension::executor::workflow::WORKFLOW_CHILD_ENV).is_some()
            && let Some(map) = request.as_object_mut()
        {
            map.insert(
                crate::workflows::scripted::WORKFLOW_CHILD_MARKER.to_string(),
                serde_json::Value::Bool(true),
            );
        }
        if let Some(map) = request.as_object()
            && let Some(refusal) = crate::workflows::scripted::refuse_nested_workflow(map)
        {
            return Err(ToolError::new(refusal));
        }
        // SUBA-152 — pi `disabledFeatureResult(params)`, the FIRST statement of `executePublic`
        // (`runs/foreground/subagent-executor.ts:7921`, calling `disabledFeatureUseError` through
        // the closure at `:5287-5291`; `executeDelegated` repeats it at `:7971`). This is the
        // runtime half of the SAFETY note `extension/schemas.ts:310` leans on — *"only optional
        // properties are dropped or added; the executor rejects disabled options and admits
        // chain/tasks at runtime"* — and until now cyrup had only the advertisement half
        // (SUBA-151's [`crate::extension::tool::schema::subagent_tool_parameters_for`], whose own
        // doc named this as the remaining work). A session that disabled a group stopped
        // ADVERTISING its params but still dispatched a caller who sent one.
        //
        // # Why this seam, and why only this seam
        //
        // `Tool::execute` is the single boundary BOTH model-facing surfaces and the RPC bridge
        // pass through: the two registrations are one `SubagentTool` differing only in
        // `description`/`allow_mutating_management` (see the `normalize_public_subagent_execution`
        // note below, which sits at this same seam for the same reason), and
        // [`crate::extension::rpc::SubagentRpcBridge`] dispatches `spawn`/`resume`/`steer` through
        // the very `SubagentTool` instance `init` registered (`extension/rpc/mod.rs:54-58`,
        // `:584`). Upstream needs TWO call sites — `executePublic`/`executeDelegated` at `:7921`/
        // `:7971` plus `extension/rpc.ts:535` — because its RPC bridge builds params and hands
        // them to a different entry point; cyrup's funnels into this one, so one call covers both
        // paths and scattering a second copy into the RPC bridge would only add a way for the two
        // to disagree.
        //
        // # Why HERE in the prologue
        //
        // Upstream's gate is `executePublic`'s first statement, ahead of
        // `normalizePublicSubagentExecution`, the workflow lowering and the single-dispatch guard.
        // Three properties of this position are load-bearing:
        //
        // 1. **It is the RAW request.** [`crate::disabled_features::disabled_feature_use_error`]
        //    tests key PRESENCE, so a declared `{"gate": null}` IS a use of `gate` — a fact the
        //    typed `SubagentToolParams` below cannot carry, since serde folds an explicit `null`
        //    into the same `None` an absent key produces.
        // 2. **It is before the `workflow` -> `workflowScript` lowering.** Upstream's own comment
        //    on the carrier check is *"Callers check the original request, before the package
        //    lowers chain/tasks into its own script."* Run after `lower_workflow_field`, a
        //    `workflow: "./x.js"` call would be refused as a `workflowScript` carrier rather than
        //    on the `workflow` param it actually sent.
        // 3. **It is before any action runs.** Nothing above it dispatches: the marker stamp and
        //    `refuse_nested_workflow` are a map write and a pure check, and every side effect —
        //    the spawn-budget charge, the single-dispatch slot, agent discovery, `route_action` —
        //    is below. So the refusal is the tool error the caller sees, with no partial work done.
        //
        // It sits just AFTER `refuse_nested_workflow` rather than before it because that guard has
        // no `executePublic` analogue to order against (it closes WORKFLOW_1 §6.3's nested-script
        // leak, which upstream prevents structurally) and it is the privilege-escalation refusal of
        // the two, so a workflow child smuggling a nested script keeps being refused as that.
        if let Some(map) = request.as_object() {
            let surface = self.executor.disabled_feature_surface().await;
            if let Some(refusal) = crate::disabled_features::disabled_feature_use_error(
                map,
                &surface,
                crate::disabled_features::DEFAULT_USE_ERROR_LABEL,
            ) {
                return Err(ToolError::new(refusal));
            }
        }
        // SUBA-150 — the `workflow` field, lowered onto the internal `workflowScript` carrier
        // before the typed parse (pi `subagent-executor.ts:7928-7958` @v0.75.0). It must run
        // AFTER `refuse_nested_workflow` above, whose `starts_a_script` test already names
        // `workflow` as one of its three disjuncts, so a workflow child asking for a nested
        // script is refused on the field it actually sent rather than on the carrier this
        // rewrites it to. See [`SubagentTool::lower_workflow_field`].
        // SUBA-174 — the resolver's PERMIT, returned rather than written into `request`. It is
        // the run's whole `runs.host` authority and it travels by ownership from here to the
        // host, which is cyrup's side channel for pi's `workflowResourcePermits` WeakMap keyed on
        // the params object (`subagent-executor.ts:5282`/`:7945`). `None` for every raw script.
        //
        // Held across the typed parse and the mode gate below, exactly as upstream holds its
        // WeakMap read across the same span (`:5314`, consumed at `:5370`). A dispatch that is
        // refused before the WORKFLOW arm simply DROPS it unconsumed, which is unforgeable-safe:
        // the value is not `Clone`, so a dropped permit is gone, not reusable.
        let workflow_resource = self.lower_workflow_field(&mut request, &call_id)?;
        // PB-9 — captured BEFORE the typed parse, which consumes `request` and (the field being
        // gone) ignores the key: pi refuses ANY present `clarify` value, `null` and non-booleans
        // included, so presence on the raw map is the test.
        let clarify_present = request
            .as_object()
            .is_some_and(|map| map.contains_key("clarify"));
        let parsed: SubagentToolParams = serde_json::from_value(request)
            .map_err(|e| ToolError::new(format!("invalid subagent tool call: {e}")))?;

        // Observe the full parsed pi-union once, keeping every field live under the workspace's
        // `-D warnings` (`dead_code`) without a non-`#[cfg(test)]` `#[allow]` — the same liveness
        // pattern the per-item `ToolTaskItem::provided_keys` calls above use.
        //
        // The list this comment used to carry ("fields no dispatch arm consumes yet: output/
        // outputMode/skill/acceptance/artifacts/includeProgress/share/sessionDir/control/
        // timeoutMs/maxRuntimeMs/chainDir, wire-ups are Tiers 3/5") is GONE because it went stale
        // — every one of those is wired now — and a stale inventory here is actively harmful: it
        // reads as license for the next unwired param to sit unnoticed.
        //
        // Note the cost this call carries. Suppressing `dead_code` also suppresses the only
        // AUTOMATIC signal that an advertised param reaches no dispatch arm, which is how
        // `chainDir` stayed silently dropped. The replacement detector is deliberate, not free:
        // `every_advertised_schema_property_is_read_outside_provided_keys` excises this very
        // function and re-checks the whole advertised set. If you add a field here to quiet a
        // warning, that test is what will stop you.
        let _ = parsed.provided_keys();

        // SUBA-100 — pi's schema declares the call `machine` `minLength: 1, maxLength: 128`
        // (`extension/schemas.ts:369` @v0.68.0) and `resolveHerdrMachinePlacement` trims and
        // validates it (`validateMachineName`, `herdr-machine.ts:66-72`). cyrup's argument
        // coercion does not enforce string lengths, so an empty machine would otherwise count as
        // "placed" below — moving `cwd` into `machineCwd` — while placing nothing, silently running
        // the call in this tool's cwd instead of the one it named. Refused here with upstream's
        // sentence before anything else reads it.
        if parsed.action.is_none()
            && let Some(machine) = parsed.machine.as_deref()
        {
            crate::placement::resolve::validate_machine_name(machine).map_err(ToolError::new)?;
        }

        // SUBA-128 — the schema's own bounds on `checkpointBeforeDeadlineMs`
        // (`extension/schemas.ts:363` @v0.71.0, `minimum: 1, maximum: 2147483647`). pi's argument
        // validation refuses an out-of-range value for EVERY call shape, before any mode runs;
        // cyrup's argument coercion does not enforce schema bounds, so they are checked here.
        if parsed.checkpoint_before_deadline_ms.is_some_and(|ms| {
            ms == 0 || ms > crate::registration::MAX_CHECKPOINT_BEFORE_DEADLINE_MS
        }) {
            return Err(ToolError::new(
                "checkpointBeforeDeadlineMs must be a positive integer no larger than 2147483647.",
            ));
        }

        // pi `resolveRequestedCwd(ctx.cwd, params.cwd)` (`subagent-executor.ts:2801`): resolved ONCE
        // up front and threaded into every dispatch arm below — management/control CRUD, the
        // background-control actions, AND execution (PARALLEL/CHAIN/SINGLE) all see the SAME
        // `effectiveCwd`/`requestCwd`, not this tool's construction-time `self.cwd` unconditionally.
        //
        // SUBA-100 — pi `remotePlacement` (`subagent-executor.ts:6176-6195` @v0.68.0): with a
        // machine — the call's own, or a single agent's `machine:` — `cwd` names a directory ON
        // THAT MACHINE, so it is kept out of every local path resolution: the request runs from
        // this tool's cwd and the typed value travels as `machineCwd`. Management/control calls
        // (`action`) keep their cwd.
        let roots = self.executor.config_snapshot().await.roots.clone();
        let placed_by_agent = parsed.machine.is_none()
            && parsed.cwd.is_some()
            && parsed.action.is_none()
            && parsed.agent.as_deref().is_some_and(|agent| {
                self.executor
                    .resolve_agent(
                        &self.cwd,
                        agent,
                        resolve_execution_agent_scope(parsed.agent_scope.as_deref()),
                        &roots,
                    )
                    // Discovery errors surface from the launch path itself.
                    .is_ok_and(|definition| definition.machine.is_some())
            });
        let remote_placement =
            parsed.action.is_none() && (parsed.machine.is_some() || placed_by_agent);
        let mut parsed = parsed;
        let effective_cwd = if remote_placement {
            parsed.machine_cwd = parsed.cwd.take();
            self.cwd.clone()
        } else {
            self.resolve_requested_cwd(parsed.cwd.as_deref())
        };

        // R-SA-128 / C8 dispatch: the `subagent` tool is a discriminated union over pi's full
        // parameter surface. Mode is selected exactly as pi's `subagent-executor` selects it — a
        // present `action` is a management/control call; otherwise `tasks[]` is top-level PARALLEL,
        // `chain[]` is CHAIN, and the bare `{agent, task?}` shape is SINGLE. All four families route
        // to real execution (the management/control CRUD via `route_action`, and the tool-driven
        // PARALLEL/CHAIN via `route_parallel_mode`/`route_chain_mode`).
        // pi's PUBLIC execution boundary — `executor.executePublic(...)`, which is what BOTH
        // model-facing registrations call at v0.43.0 (`extension/index.ts:508,532` for the root
        // orchestrator and `extension/fanout-child.ts:184` for the child-safe fanout tool), in
        // place of the `executor.execute(...)` they called at v0.34.0. `Tool::execute` is cyrup's
        // single equivalent of that seam: both registrations are one `SubagentTool` differing only
        // in `description`/`allow_mutating_management`, so applying the normalization here applies
        // it to exactly the two surfaces upstream applies it to, and to nothing else. See
        // [`normalize_public_subagent_execution`] for what is and is not ported out of upstream's
        // `extension/public-execution.ts`.
        let action =
            normalize_public_subagent_execution(parsed.action.as_deref(), clarify_present)?;
        if let Some(action) = action {
            return self
                .route_action(action, &parsed, &effective_cwd, &cancel)
                .await;
        }

        // SCOPE_18 — hoisted from below the guard so `is_background` can decide, before acquiring
        // anything, whether this dispatch is even subject to R-SA-069 at all.
        let cfg = self.executor.config_snapshot().await;
        // SUBA-002 follow-up — the DEPTH guard must precede the charge. pi checks the recursion
        // ceiling at `subagent-executor.ts:3297-3312`, well ahead of `reserveSubagentSpawns`
        // (`:3434-3441`), so a dispatch the ceiling will refuse never spends a spawn from the
        // per-SESSION budget. cyrup's own R-SA-055 guard lives one level down — inside
        // `run_foreground`/`spawn_background`/`run_or_background_graph`, i.e. strictly AFTER this
        // charge — so without this rung a depth-blocked call was billed and then rejected, and a
        // subagent pinned at max depth could drain its parent session's budget by repeatedly asking
        // for children it can never have. The downstream guards stay exactly as they are (they are
        // the SAFETY-CRITICAL ones, ahead of discovery/IO); this is a pure env+config read that
        // makes the ordering match pi's. It changes no charge COUNT: this remains the tool path's
        // one and only reserve. [SCOPE_18: moved verbatim from its old position immediately before
        // the depth-exceeded check below — still true, unchanged by the hoist.]
        let depth = resolve_effective_depth(cfg.max_subagent_depth);

        // SUBA-178 — pi `subagent-executor.ts:7524-7549` @ad11b7ab: the agents this call selects
        // (`agent`, `tasks[].agent`, every `chain` step's agents), resolved once. A launcher agent
        // goes to the background whenever the caller OMITTED `async`, even over the agent's own
        // `async: false` and `asyncByDefault: false` — decided HERE, before `is_background`, so a
        // forced-background launch takes no foreground dispatch token. The refusals themselves run
        // below, after acceptance and before the depth guard and the spawn charge.
        let requested_async = parsed.r#async;
        let launcher_selection = self.launcher_selected_agents(&parsed, &effective_cwd, &roots);
        let launcher_agent = launcher_selection
            .iter()
            .find(|agent| agent.launcher.is_some())
            .cloned();
        if launcher_agent.is_some() && requested_async.is_none() {
            parsed.r#async = Some(true);
        }

        // R-SA-069 single-dispatch guard (pi `executeWithSingleDispatchGuard`): pi checks
        // `subagentInProgress` ONLY when `runsForeground` is true (`!(dispatchParams.async ??
        // deps.asyncByDefault)` — i.e. an effectively async dispatch is exempt, exactly like the
        // `action` exemption above). `is_background` is that same `runsForeground` computation,
        // already trusted at the three mode arms below (`routing.rs` single/parallel/chain);
        // reusing it here — rather than re-deriving a second copy — is the whole fix. For a
        // FOREGROUND dispatch the slot is released once this dispatch fully completes, including
        // on error (the RAII `DispatchToken`'s `Drop` — pi's `finally { subagentInProgress =
        // false }`); a background dispatch holds no token at all.
        let _dispatch_token = if parsed.is_background(&cfg, depth.current_depth) {
            None
        } else {
            match self.dispatch_guard.try_acquire() {
                Some(token) => Some(token),
                None => return Err(ToolError::new(duplicate_subagent_call_text())),
            }
        };

        // pi `validateExecutionInput`'s mode-exclusivity gate (`subagent-executor.ts:1736-1754`,
        // `hasChain`/`hasTasks`/`hasSingle` computed at `2995-2997`): a mode is selected by a
        // NON-EMPTY `chain`/`tasks` array, not merely by the field being present — an explicit
        // `tasks: []` or `chain: []` MUST fall through to this "provide exactly one mode" error
        // rather than silently executing as an empty parallel run / empty chain.
        //
        // WORKFLOW_2: a `workflowScript` is a FOURTH mode. The blank-after-trim test mirrors the
        // existing arms' non-empty-array test and upstream's own `workflowScript must not be
        // empty.` — a `workflowScript: ""` must fall through to this same error rather than be
        // dispatched and then refused by the engine.
        let has_workflow = parsed
            .workflow_script
            .as_ref()
            .is_some_and(|s| !s.trim().is_empty());
        let has_chain = parsed.chain.as_ref().is_some_and(|c| !c.is_empty());
        let has_tasks = parsed.tasks.as_ref().is_some_and(|t| !t.is_empty());
        let has_single = !has_chain && !has_tasks && !has_workflow && parsed.agent.is_some();
        if usize::from(has_chain)
            + usize::from(has_tasks)
            + usize::from(has_single)
            + usize::from(has_workflow)
            != 1
        {
            return Err(ToolError::new(format!(
                "Provide exactly one mode. Agents: {}",
                self.discovered_agent_names_joined(&effective_cwd).await
            )));
        }

        // pi `validateExecutionInput`'s acceptance gate (`subagent-executor.ts:1757-1762`), in pi's
        // own position: immediately after the mode-exclusivity check and before agent resolution or
        // any spawn. Covers the top-level SINGLE `acceptance` AND every `tasks[]`/`chain[]` item's
        // own — SUBA-N04, since those items' policies now really do reach their children.
        let acceptance_errors = validate_execution_acceptance(&parsed);
        if !acceptance_errors.is_empty() {
            return Err(ToolError::new(acceptance_errors.join(" ")));
        }

        // SUBA-178 — pi `subagent-executor.ts:7541-7549` @ad11b7ab, "before fan-out admission or
        // a session directory exists": a launcher wraps the BACKGROUND runner only, so an explicit
        // `async: false` is refused (checked on the RAW request, so `forceTopLevelAsync` cannot
        // hide it, exactly as upstream checks `normalizedParams.async`), and every selected agent's
        // launcher must resolve from the user config and not combine with a machine or an external
        // runner. Ahead of the depth guard and `reserve_subagent_spawns`, so a refused launch
        // spends no session spawn budget, takes no capacity slot and creates no run directory.
        if let Some(agent) = &launcher_agent {
            if requested_async == Some(false) {
                return Err(ToolError::new(
                    crate::runner_launcher::foreground_launcher_error(
                        &agent.name,
                        agent.launcher.as_deref().unwrap_or_default(),
                    ),
                ));
            }
            for agent in &launcher_selection {
                crate::runner_launcher::resolve_agent_runner_launcher(
                    &agent.name,
                    agent.launcher.as_deref(),
                    agent.runner.as_ref(),
                    cfg.runner_launchers.as_ref(),
                    parsed.machine.as_deref().or(agent.machine.as_deref()),
                )
                .map_err(ToolError::new)?;
            }
        }

        // pi `reserveSubagentSpawns` (`subagent-executor.ts:266-282`, called at `:3434-3441` right
        // after the mode is settled and before any `ExecutionContextData` is built): charge this
        // dispatch's worst-case spawn count against the SESSION-wide budget
        // (`config.maxSubagentSpawnsPerSession`, default 40) and reject the whole call — never a
        // partial fan-out — once the session has exhausted it. The budget is per SESSION, not per
        // turn, and the reservation is billed up front, so a run that fails later still counts.
        //
        // [CYRUP-DELTA — UNPORTED, not accepted] pi runs
        // `validateExecutionChainBindings` immediately BEFORE this
        // reserve; in this crate that validation lives inside `route_chain_mode`, so a structurally
        // invalid chain is billed here and rejected a moment later. Moving the reserve past the
        // routing call would instead bill each mode arm separately (and twice for a chain that
        // re-enters), which is the worse divergence; the over-charge only affects a call that was
        // going to error anyway.
        if crate::spawn::depth::is_blocked(&depth) {
            return Err(ToolError::new(
                SubagentError::DepthExceeded {
                    current: depth.current_depth,
                    max: depth.max_depth,
                }
                .to_string(),
            ));
        }
        if let Err(limit_notice) = self.executor.reserve_subagent_spawns(
            count_requested_subagent_spawns(&parsed, &cfg),
            cfg.max_subagent_spawns_per_session,
        ) {
            return Err(ToolError::new(limit_notice));
        }

        // pi `canonicalizeExecutionParams` (`subagent-executor.ts:4923-4925`), in pi's own position:
        // after the mode is settled and the budget charged, immediately before the mode arm runs. An
        // alias is rewritten to the agent's canonical name HERE so every downstream surface (persona
        // maps, chain bookkeeping, status rows, result summaries) names the real agent; an ambiguous
        // alias aborts the whole dispatch.
        let canonicalized = self
            .canonicalize_execution_params(&parsed, &effective_cwd)
            .await?;
        let parsed: &SubagentToolParams = canonicalized.as_ref().unwrap_or(&parsed);

        // DURABLE MISSIONS (pi `subagent-executor.ts:5100-5127` @v0.43.0): resolve or create the
        // mission BEFORE the run starts, then fold the settled result back onto it. Upstream wraps
        // its whole execution path in exactly this pair, and this is cyrup's single equivalent
        // seam — all three mode arms below settle through it.
        //
        // The error discipline is upstream's, not an invention: an EXPLICIT `mission`/`missionId`
        // makes a mission failure fatal to the call (the caller asked for mission tracking and did
        // not get it), while an automatic binding degrades to a non-fatal `details.missionWarning`
        // so mission bookkeeping can never take down a run that would otherwise have succeeded.
        // SUBA-135 — pi `preflightLaunchCwd(requestedCwd, effectiveCwd)` (`runs/shared/launch-cwd.ts`
        // @v0.71.0; applied by the foreground run, `execution.ts:1604`, and by the async launch,
        // `async-execution.ts:649`): a typed `cwd` that is missing or not a directory is refused by
        // name, with the typed spelling, before anything is launched or written. It sits AHEAD of
        // the mission binding below because cyrup's mission store lives UNDER the project root
        // (`missions/store.rs`, [CYRUP-DELTA] `<projectRoot>/.cyrup-subagents/missions`, where
        // upstream keys an agent-dir directory by a hash of the root): binding first would create
        // the typo'd directory and run the child in it. A placed launch moved `cwd` to
        // `machine_cwd` (a directory on the machine), so there is nothing local to check.
        if let Some(requested) = parsed
            .cwd
            .as_deref()
            .filter(|requested| !requested.is_empty())
            && let Some(refusal) =
                crate::exec::launch_cwd::preflight_launch_cwd(requested, &effective_cwd)
        {
            return Err(ToolError::new(refusal));
        }

        let explicit_mission = parsed.mission_id.is_some() || parsed.mission.is_some();
        let mission_config = cfg.missions.clone();
        let (mission_binding, mission_warning) = prepare_mission_binding_for_dispatch(
            &parsed.mission_launch_params(),
            &effective_cwd,
            mission_config.as_ref(),
            self.executor
                .host_services()
                .and_then(|s| s.session_id())
                .as_deref(),
            explicit_mission,
        )?;

        // WORKFLOW_2: `has_workflow` is checked FIRST because `route_workflow_mode` owns its own
        // concurrency semantics and should not read as an afterthought to the other three. Arm
        // ORDER is free here — `parsed` was rebound to a `&SubagentToolParams` above, so all four
        // arms share one shared reference and nothing is moved (note: `parsed`, never `&parsed`).
        let outcome = if has_workflow {
            // WORKFLOW_20 — WORKFLOW is the one arm that reads the binding it was already given:
            // a mission-bound workflowScript gets that mission's durable `state` scratchpad.
            // `as_ref()` is a shared borrow that ends with the call, so the settle half's own
            // `mission_binding.as_ref()` below is unaffected.
            self.route_workflow_mode(
                &call_id,
                parsed,
                &effective_cwd,
                crate::extension::tool::routing::WorkflowDispatchBindings {
                    mission: mission_binding.as_ref(),
                    resource: workflow_resource,
                },
                on_update,
                cancel,
            )
            .await
        } else if has_tasks {
            self.route_parallel_mode(parsed, &effective_cwd, cancel)
                .await
        } else if has_chain {
            self.route_chain_mode(parsed, &effective_cwd, cancel).await
        } else {
            // C19: SINGLE mode is the one shape wired for live progress today — its foreground
            // child's NDJSON stream is folded and forwarded through `on_update` (`route_single` ->
            // `run_foreground_streaming`). WORKFLOW is the second (above, same mechanism, one
            // forwarding sink per child). The tool-driven PARALLEL/CHAIN shapes still surface
            // progress only on completion; streaming their fan-out is the remaining live-progress
            // work (their per-child folds would multiplex through the same
            // `SubagentUpdatePayload.progress[]`).
            self.route_single(parsed, &effective_cwd, on_update, cancel)
                .await
        };

        attach_mission_to_tool_outcome(
            outcome,
            mission_binding.as_ref(),
            mission_warning,
            explicit_mission,
        )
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

    /// T6 parity regression (pi `extension/fanout-child.ts:174-186` @v0.43.0): the fanout child's
    /// restricted tool must advertise pi's exact 3-line child-safe description — NOT the full
    /// orchestrator prompt — so the model inside a fanout child is told up front which actions are
    /// blocked. Pre-fix, `SubagentTool::description()` returned `SUBAGENT_TOOL_DESCRIPTION`
    /// unconditionally regardless of mode, so this assertion fails against the pre-fix behavior.
    ///
    /// The expected text is transcribed from `fanout-child.ts:178-180` @v0.43.0 and is byte-exact.
    /// It previously carried two divergences the old assertion pinned rather than caught: a `stop`
    /// in the allowed list that upstream has at NEITHER tag, and a missing eighth blocked verb
    /// `grant-spawn-budget` (with v0.34.0's "Agent config mutation actions" lead-in instead of
    /// v0.43.0's "Mutating management actions").
    /// A `SubagentToolParams` with every field absent — the struct has no `Default` (it is
    /// deserialize-only), so the empty JSON object is how a test builds one.
    fn empty_params() -> SubagentToolParams {
        serde_json::from_value(serde_json::json!({})).expect("an empty params object parses")
    }

    /// pi lists `watchdog.configure` in `MUTATING_MANAGEMENT_ACTIONS`
    /// (`subagent-executor.ts:151` @v0.43.0), so a fanout child may READ the watchdog's state but
    /// must not rewrite the parent's watchdog settings — the same rule the CRUD verbs get.
    #[tokio::test]
    async fn a_child_safe_tool_refuses_watchdog_configure_but_allows_the_read_only_verbs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let executor = Arc::new(SubagentExecutor::new());
        let child_safe =
            SubagentTool::new_child_safe(Arc::clone(&executor), dir.path().to_path_buf());
        let refused = child_safe
            .route_watchdog_action("watchdog.configure", &empty_params(), dir.path())
            .await
            .expect_err("a child-safe tool must refuse the mutating watchdog verb");
        assert_eq!(
            refused.to_string(),
            "Action 'watchdog.configure' is not available from child-safe subagent fanout mode."
        );
        // The three read-only verbs still answer (with "runtime is unavailable", since this tool
        // has no watchdog bound) rather than being refused for being child-safe.
        for action in [
            "watchdog.status",
            "watchdog.check",
            "watchdog.recommend-model",
        ] {
            let outcome = child_safe
                .route_watchdog_action(action, &empty_params(), dir.path())
                .await;
            let text = match outcome {
                Ok(result) => format!("{:?}", result.content),
                Err(error) => error.to_string(),
            };
            assert!(
                !text.contains("child-safe subagent fanout mode"),
                "{action} must not be refused as child-safe: {text}"
            );
        }
        // The full tool is not restricted at all.
        let full = SubagentTool::new(executor, dir.path().to_path_buf());
        let full_outcome = full
            .route_watchdog_action("watchdog.configure", &empty_params(), dir.path())
            .await;
        let full_text = match full_outcome {
            Ok(result) => format!("{:?}", result.content),
            Err(error) => error.to_string(),
        };
        assert!(
            !full_text.contains("child-safe subagent fanout mode"),
            "{full_text}"
        );
    }

    /// Both variants of the subagent tool must carry pi's `label: "Subagent"`
    /// (`pi-subagents/src/extension/index.ts:598`, `src/extension/fanout-child.ts:177`).
    ///
    /// `Tool::label`'s default is `None` (`cyrup-core/src/tool.rs:103-106`) and the transcript's
    /// tool-row renderer falls back to `name()` on `None`, so before the fix the row read
    /// `subagent` — the raw wire name — instead of "Subagent". The omission was invisible because
    /// every sibling tool in this crate (`WaitTool`, `SubagentSupervisorTool`,
    /// `StructuredOutputTool`) does override it, so the impl looked complete next to them.
    #[test]
    fn both_subagent_tool_variants_carry_pis_subagent_label() {
        let executor = Arc::new(SubagentExecutor::new());
        let full = SubagentTool::new(executor.clone(), PathBuf::from("/tmp"));
        let child_safe = SubagentTool::new_child_safe(executor, PathBuf::from("/tmp"));

        assert_eq!(
            Tool::label(&full),
            Some("Subagent"),
            "a `None` label silently renders the tool row as the raw name `subagent`"
        );
        assert_eq!(Tool::label(&child_safe), Some("Subagent"));
        assert_ne!(
            Tool::label(&full).map(str::to_string),
            Some(Tool::name(&full).to_string()),
            "the label must be the display form, not the wire name the default falls back to"
        );
    }
}
