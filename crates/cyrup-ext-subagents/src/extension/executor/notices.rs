//! The control-notice and completion-watcher pipeline: the foreground-control notifier pump,
//! sink resolution, watcher install/teardown and goal-continuation notices.

use std::path::Path;
use std::sync::Arc;

use cyrup_core::CancelToken;

use crate::background::RunId;
use crate::extension::executor::SubagentExecutor;
use crate::extension::executor::paths::{default_async_root_in, default_results_dir_in};
use crate::extension::tool::mission::MissionSyncCompletionObserver;

/// One live foreground run's control surface (pi `SubagentState.foregroundControls`'s per-entry
/// shape, `shared/types.ts`): the soft-interrupt token for its current attempt, plus the live
/// message-route coordinates (`currentAgent`/`currentIndex`) a nested-control "resume" request
/// resolves to the SAME [`crate::spawn::intercom_target::resolve_subagent_intercom_target`] string
/// the child registered its broker presence under at spawn.
#[derive(Clone)]
pub(crate) struct ForegroundControlEntry {
    /// Fires this run's soft interrupt (pi `control.interrupt?.()`); shared with the live
    /// [`crate::exec::RunOptions::interrupt`] token the running child's own attempt loop races against.
    pub(crate) interrupt: CancelToken,
    /// Fires this run's DETACH (pi `control.detach?.()`, `slash-commands.ts:993`), lifted from the
    /// live child by `syncCurrentChild` (`foreground-control.ts:59`) and cleared by
    /// `clearCurrentChild` (`:83`).
    ///
    /// `None` while the run has no detach-ready attempt — upstream's own `if (input.detach)` guard
    /// (`foreground-control.ts:119`), which exists because an attempt only publishes its callback
    /// once its coordinator is live (`execution.ts:1372`'s `onDetachReady`).
    ///
    /// **Deliberately not a [`CancelToken`].** A cancel means *stop*; the whole point of a detach
    /// is that the child keeps running. The handle answers accept-or-refuse instead, because
    /// upstream's `detach()` returns a `bool` that `/subagents-detach` renders as a distinct
    /// sentence. See [`crate::extension::executor::detach`] for the handshake and every string.
    pub(crate) detach: Option<crate::extension::executor::detach::ForegroundDetachHandle>,
    /// The run's current step agent name (pi `control.currentAgent`); `None` means no live message
    /// route exists yet (pi's "has no active child message route" guard).
    pub(crate) current_agent: Option<String>,
    /// The run's current step's flat child index (pi `control.currentIndex ?? 0`).
    pub(crate) current_index: Option<usize>,
    /// The run's live control activity state (pi `control.currentActivityState`, read by
    /// `isForegroundNoticeStillActionable`, `extension/control-notices.ts:59-65` @v0.34.0): a debounced
    /// foreground notice is only delivered while this is still `NeedsAttention`. Updated by
    /// [`SubagentExecutor::foreground_control_notifier`] on every raised control event (pi
    /// `applyControlEventToRememberedForegroundRun`, `subagent-executor.ts:549-570` @v0.43.0).
    pub(crate) current_activity_state: Option<crate::background::ActivityState>,
    /// pi `ForegroundRunControl.mode` (`shared/types.ts:1506`) — the agent label the fleet roster
    /// falls back to when no `currentAgent` is known (`fleet.ts:166`) and the `Mode:` line of the
    /// detail pane (`fleet.ts:248`). Fixed for a run's lifetime.
    pub(crate) mode: crate::background::RunMode,
    /// pi `ForegroundRunControl.description` (`shared/types.ts:1509`) — the caller's task, rendered
    /// as the roster row's identity and the detail pane's `Task` line (`fleet.ts:170,434-437`).
    pub(crate) description: Option<String>,
    /// pi `ForegroundRunControl.currentTool` (`fleet.ts:252`) — the tool in flight, refreshed from
    /// every raised control event alongside [`Self::current_activity_state`].
    pub(crate) current_tool: Option<String>,
    /// pi `ForegroundRunControl.currentPath` (`fleet.ts:252`).
    pub(crate) current_path: Option<String>,
    /// pi `ForegroundRunControl.turnCount` (`fleet.ts:253`).
    pub(crate) turn_count: Option<u64>,
    /// pi `ForegroundRunControl.toolCount` (`fleet.ts:254`).
    pub(crate) tool_count: Option<u64>,
    /// pi `ForegroundRunControl.tokens` (`fleet.ts:255`).
    pub(crate) tokens: Option<u64>,
    /// pi `ForegroundRunControl.startedAt` (`shared/types.ts:1507`) — epoch millis at registration.
    /// Added for the FleetView port: `fleet-status.ts:174` renders the elapsed time from it and
    /// `fleet.ts:251` renders it as the run's ISO `Started:` line, both of which would otherwise
    /// read as 1970.
    pub(crate) started_at: i64,
    /// pi `ForegroundRunControl.updatedAt` (`shared/types.ts:1508`) — the key
    /// `collectFleetSnapshot` sorts live foreground rows on, newest first (`fleet.ts:142`). Bumped
    /// on every control-event activity-state transition, which is the only liveness signal cyrup's
    /// foreground registry observes.
    pub(crate) updated_at: i64,
    /// pi `ForegroundRunControl.sessionId` (`shared/types.ts:2145-2146`), whose own comment is
    /// *"required for public fleet projection"*. The gate key WORKFLOW_11's S6 filter and
    /// `fleet-view.ts:404` both read. `Option<SessionId>`, NEVER `Option<String>`: the whole
    /// session-partitioning programme exists because an opaque token compared as a raw string is
    /// how two instances consume each other's runs (`identity/session_id.rs`).
    pub(crate) session_id: Option<crate::identity::SessionId>,
    /// pi `ForegroundRunControl.parentWorkflowRunId` (`:2141-2142`) — the workflow shell that owns
    /// this live child. `None` for a plain foreground run; `Some` only for a child launched by
    /// `WorkflowRunHost::launch`. This is `controlIsLiveInWorkflow`'s first term
    /// (`workflow-foreground-steering.ts:32-35`) and S6's filter key (`run-status.ts:611`).
    pub(crate) parent_workflow_run_id: Option<RunId>,
    /// pi `ForegroundRunControl.workflowKey` (`:2143-2144`) — the stable lane key this child was
    /// launched under. Typed, like every other key read in this crate, so a malformed value cannot
    /// enter through this door (`workflows/key.rs`: no `Deserialize` derive, `parse` is the only
    /// constructor).
    pub(crate) workflow_key: Option<crate::workflows::WorkflowKey>,
    /// pi `ForegroundRunControl.cwd` (`:2150-2151`) — the effective working directory live
    /// transcript artifacts resolve against (`fleet.ts:344`). Carried on the ENTRY rather than
    /// re-derived by each reader, which is what `fleet_state` does today (`status.rs:231`) and is
    /// wrong the moment a workflow child runs in a different cwd from the tool call.
    pub(crate) cwd: Option<std::path::PathBuf>,
    /// pi `ForegroundRunControl.sessionName` (`:2153-2154`) — the child session's display name.
    /// Synced up from the live child by `sync_current_child` exactly as upstream does
    /// (`foreground-control.ts:41`), never written directly.
    pub(crate) session_name: Option<String>,
    /// pi `ForegroundRunControl.activeChildren` (`:2173-2174`) — the live children this run is
    /// independently tracking. A `BTreeMap`, not a `HashMap`: every upstream reader sorts the keys
    /// before use (`run-status.ts:689`, `workflow-foreground-steering.ts:135`, `fleet.ts:223`), and
    /// an ordered map makes that sort a no-op instead of a per-render allocation.
    ///
    /// `.is_empty()` is the predicate WORKFLOW_7/WORKFLOW_11 gate on — pi's
    /// `(control.activeChildren?.size ?? 0) > 0`.
    pub(crate) active_children: std::collections::BTreeMap<
        usize,
        crate::extension::executor::foreground_control::ForegroundChildEntry,
    >,
}

#[cfg(test)]
impl ForegroundControlEntry {
    /// Test-only: a minimal live control carrying only the fields the detach resolver and the
    /// `/subagents-detach` handler read — `mode`, `updated_at` and `detach`.
    ///
    /// One constructor rather than a hand-written 19-field literal per test file, so a future
    /// field addition does not have to be threaded through several copies of the same fixture.
    pub(crate) fn for_test(
        mode: crate::background::RunMode,
        updated_at: i64,
        detach: Option<crate::extension::executor::detach::ForegroundDetachHandle>,
    ) -> Self {
        Self {
            interrupt: CancelToken::new(),
            detach,
            current_agent: None,
            current_index: None,
            current_activity_state: None,
            mode,
            description: None,
            current_tool: None,
            current_path: None,
            turn_count: None,
            tool_count: None,
            tokens: None,
            started_at: updated_at,
            updated_at,
            session_id: None,
            parent_workflow_run_id: None,
            workflow_key: None,
            cwd: None,
            session_name: None,
            active_children: std::collections::BTreeMap::new(),
        }
    }
}

/// How long [`ForegroundControlNotifier::flush`] waits for the notice pump to acknowledge that it
/// has drained every event raised before teardown.
///
/// A bound (rather than an unbounded await) is deliberate and load-bearing: the pump is a spawned
/// task, and a runtime being shut down — or a pump that has already exited because every
/// [`crate::exec::control::ControlEventSink`] clone was dropped — must degrade to "stop waiting and
/// finish tearing the run down", never to a hang inside a tool call. The value is generous relative
/// to the work being flushed (each queued event is two short mutex sections plus arming a timer),
/// so a timeout here means something is genuinely wrong, not that the pump was merely busy.
const FOREGROUND_CONTROL_FLUSH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// One message on a foreground run's ordered control-notice pump (see
/// [`SubagentExecutor::foreground_control_notifier`]).
enum ForegroundControlPumpMsg {
    /// A raised control event to project + (possibly) surface as a transcript notice. Boxed so the
    /// enum's size is not dominated by [`crate::exec::control::ControlEvent`]'s many optional
    /// fields, given the far more common `Flush` variant carries only a oneshot sender.
    Event(Box<crate::exec::control::ControlEvent>),
    /// A teardown barrier: the pump acknowledges it only after every event queued ahead of it has
    /// been fully applied.
    Flush(tokio::sync::oneshot::Sender<()>),
}

/// One foreground run's control-notice notifier: the sync [`crate::exec::control::ControlEventSink`]
/// handed to [`crate::exec::RunOptions::on_control_event`], plus the handle its owner uses to drain
/// the pump before declaring the run over.
///
/// See [`SubagentExecutor::foreground_control_notifier`] for why the pump exists at all.
pub(crate) struct ForegroundControlNotifier {
    sink: crate::exec::control::ControlEventSink,
    tx: tokio::sync::mpsc::UnboundedSender<ForegroundControlPumpMsg>,
}

impl ForegroundControlNotifier {
    /// The sink to install on [`crate::exec::RunOptions::on_control_event`].
    pub(crate) fn sink(&self) -> crate::exec::control::ControlEventSink {
        self.sink.clone()
    }

    /// Block until every control event raised so far has been applied to the notice machine's live
    /// projection — the happens-before that lets the caller run pi's teardown sequence
    /// (`clearPendingForegroundControlNotices(state, runId)` then
    /// `state.foregroundControls.delete(runId)`, `subagent-executor.ts:3579-3581` @v0.34.0) without
    /// a still-unpolled event racing in behind it and resurrecting the finished run.
    ///
    /// Never fails and never hangs: a closed channel (pump already exited) and an expired
    /// [`FOREGROUND_CONTROL_FLUSH_TIMEOUT`] both mean "there is nothing left that can be waited
    /// for", and both simply return.
    pub(crate) async fn flush(&self) {
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        if self
            .tx
            .send(ForegroundControlPumpMsg::Flush(ack_tx))
            .is_err()
        {
            return;
        }
        let _ = tokio::time::timeout(FOREGROUND_CONTROL_FLUSH_TIMEOUT, ack_rx).await;
    }
}
impl SubagentExecutor {
    /// The effective background-completion sink to install this session (R-SA-101). Precedence:
    /// an explicitly-injected [`Self::with_completion_sink`] override (a test's scripted sink) →
    /// a live [`crate::background::watch::HostServicesCompletionSink`] when the P-1 `host_services` slot is bound (the real
    /// turn-injecting sink) → the graceful-degradation [`crate::background::watch::LoggingCompletionSink`]
    /// (stderr log + delete) when no host handle is present (the SDK-embedder / headless default).
    ///
    /// SUBA-017 — only the HOST arm batches: it is the one that starts turns, and it is the
    /// injector, which is the only seam that can order a failure behind the held successes it
    /// flushes (`background::watch::batch`). The override arm (a test's scripted sink) and the
    /// logging arm (no turn to save) deliver per run exactly as before, so every per-run-counting
    /// test keeps its meaning. `batch` is the resolved `completionBatch` and `ownership` the SAME
    /// handle the watcher consumes against, re-checked per member when a held group is emitted.
    fn effective_completion_sink(
        &self,
        batch: crate::background::watch::CompletionBatchConfig,
        ownership: crate::background::delivery::ResultDeliveryOwnership,
    ) -> Arc<dyn crate::background::watch::CompletionSink> {
        if let Some(sink) = &self.completion_sink_override {
            return sink.clone();
        }
        if let Some(services) = self.host_services() {
            return Arc::new(
                crate::background::watch::BatchingHostServicesCompletionSink::new(
                    services, batch, ownership,
                ),
            );
        }
        Arc::new(crate::background::watch::LoggingCompletionSink)
    }

    /// The effective control-notice delivery sink, resolved per delivery with the same precedence
    /// as [`Self::effective_completion_sink`]: an explicit [`Self::with_control_notice_sink`]
    /// override → the live [`crate::tui::notices::HostServicesControlNoticeSink`] (pi's
    /// `pi.sendMessage`) when the P-1 host-services slot is bound → the stderr
    /// [`crate::tui::notices::LoggingControlNoticeSink`].
    fn effective_control_notice_sink(&self) -> Arc<dyn crate::tui::notices::ControlNoticeSink> {
        if let Some(sink) = &self.control_notice_sink_override {
            return Arc::clone(sink);
        }
        if let Some(services) = self.host_services() {
            return Arc::new(crate::tui::notices::HostServicesControlNoticeSink::new(
                services,
            ));
        }
        Arc::new(crate::tui::notices::LoggingControlNoticeSink)
    }

    /// pi `createForegroundControlNotifier` (`subagent-executor.ts:1582-1611`) +
    /// `emitControlNotification` (`:505-535`) + the `SUBAGENT_CONTROL_EVENT` listener it feeds
    /// (`extension/index.ts:637-661` → `handleSubagentControlNotice`), collapsed into the one
    /// callback [`crate::exec::RunOptions::on_control_event`] takes, plus the ORDERED hand-off that
    /// callback needs in a multi-threaded runtime (see "Ordering", below). All line numbers are
    /// `@v0.34.0`.
    ///
    /// Per raised event, in the source's own order:
    ///
    /// 1. Refresh the live `foregroundControls` entry's `currentActivityState` — pi assigns it from
    ///    the child's progress fold (`subagent-executor.ts:2972`), and it is what the debounced
    ///    notice's actionability re-check (`isForegroundNoticeStillActionable`,
    ///    `control-notices.ts:59-65` @v0.34.0) reads a second later.
    /// 2. Resolve `childIntercomTarget` exactly as `emitControlNotification` does
    ///    (`:512-513`): `intercomBridge.active ? resolveSubagentIntercomTarget(event.runId,
    ///    event.agent, event.index) : undefined`. It is not decoration — it renders the
    ///    "Direct intercom target: …" line of the notice body AND is the leading component of the
    ///    dedup key (`controlNotificationKey`, `shared/subagent-control.ts:142-145`).
    /// 3. `shouldNotifyControlEvent` (already applied one layer down —
    ///    [`crate::exec::control::ControlMonitor::emit_control_event`] gates on it before this sink
    ///    is ever called) and then the `notifyChannels.includes("event")` CHANNEL gate (`:521`). A
    ///    config whose channels exclude `event` still raises the event onto
    ///    [`crate::exec::SingleResult::control_events`], it just delivers no transcript notice.
    /// 4. `handleSubagentControlNotice`'s own first line: `active_long_running` is NEVER surfaced
    ///    as a transcript notice (`control-notices.ts:50`) — it is informational telemetry only.
    /// 5. Hand the notice to [`crate::tui::notices::ControlNoticeState`], which owns the debounce,
    ///    the at-fire-time actionability re-check and the at-most-once dedup.
    ///
    /// # Ordering (SUBA-N05) — why this returns a pump, not just a closure
    ///
    /// Upstream's whole pipeline is synchronous on one event-loop thread: `onControlEvent` →
    /// `emitControlNotification` → `pi.events.emit` → the listener → `handleSubagentControlNotice`
    /// all run to completion, in raise order, before the child's stdout reader resumes. cyrup's
    /// notice state lives behind a `tokio::sync::Mutex`, so the hand-off must be async while this
    /// sink is sync.
    ///
    /// The previous revision did that with a bare `tokio::spawn` PER EVENT, which silently gave up
    /// two properties upstream has by construction:
    ///
    /// - **Order.** N spawned tasks are scheduled, not sequenced. Two events raised microseconds
    ///   apart could apply their `observe_run` projections in either order, leaving the
    ///   actionability oracle holding the OLDER of the two views.
    /// - **A happens-before against run teardown.** `run_foreground_impl` calls `forget_run` once
    ///   the run settles. Nothing ordered a late event's spawned task against it, so a task that
    ///   had not been polled yet would `observe_run` AFTER `forget_run` — resurrecting a finished
    ///   run in `live_runs` permanently (nothing ever removes it again) and making its pending
    ///   notice pass the "is this run still tracked" check it is supposed to fail.
    ///
    /// Both are fixed by funnelling every event through ONE unbounded mpsc into ONE pump task:
    /// `UnboundedSender::send` is non-blocking and callable from this sync closure, and the channel
    /// is FIFO, so the pump applies events in exactly raise order. Teardown then sends a
    /// [`ForegroundControlNotifier::flush`] marker through the SAME channel and awaits its ack,
    /// which — again by FIFO — cannot arrive until every previously-raised event has been fully
    /// applied. The ack wait is bounded ([`FOREGROUND_CONTROL_FLUSH_TIMEOUT`]) so a pump that has
    /// already exited, or a runtime being torn down, degrades to "proceed" rather than to a hang.
    ///
    /// # The `intercom` channel leg
    ///
    /// `emitControlNotification`'s second leg (`:524-530`) emits `SUBAGENT_CONTROL_INTERCOM_EVENT`
    /// onto pi's in-process event bus. At the ported baseline that bus event has NO delivering
    /// subscriber anywhere in `pi-subagents` — the only consumers are `runs/background/wait.ts`,
    /// which lists it purely as a WAKE channel (`runs/background/wait.ts:136-141` @v0.34.0), and
    /// `async-job-tracker.ts:160-166`, which re-emits it for the async source. Nothing in upstream
    /// actually sends that message to the broker; an out-of-tree extension subscribing to the bus
    /// would. cyrup has no such bus, and its `wait` is documented poll-only
    /// (`background/wait.rs:32`), so there is no cyrup-side subscriber for this leg to feed either.
    /// The rendered body is ported and tested
    /// ([`crate::exec::control::format_control_intercom_message`]); the gate that decides whether
    /// it would be sent is honoured below, so re-adding a delivery target is a call-site change.
    pub(crate) fn foreground_control_notifier(
        &self,
        run_id: RunId,
        agent: String,
        config: crate::exec::control::ResolvedControlConfig,
    ) -> ForegroundControlNotifier {
        let foreground_controls = Arc::clone(&self.foreground_controls);
        let notices = Arc::clone(&self.notices);
        let notice_sink = self.effective_control_notice_sink();
        // pi's `intercomBridge.active && intercomBridge.orchestratorTarget` predicate; this crate's
        // equivalent live-bridge signal is the same one `RunOptions::orchestrator_intercom_target`
        // is built from, so a headless/no-intercom session resolves no child target at all.
        let bridge_active = self.orchestrator_intercom_target().is_some();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<ForegroundControlPumpMsg>();

        let pump_run_id = run_id.clone();
        let pump_agent = agent.clone();
        drop(tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let event = match msg {
                    ForegroundControlPumpMsg::Flush(ack) => {
                        // FIFO: every event queued before this marker has already been applied.
                        let _ = ack.send(());
                        continue;
                    }
                    ForegroundControlPumpMsg::Event(event) => *event,
                };
                // (2) pi `emitControlNotification`'s `childIntercomTarget` (`:512-513`).
                let child_intercom_target = bridge_active.then(|| {
                    crate::spawn::intercom_target::resolve_subagent_intercom_target_opt(
                        &event.run_id,
                        &event.agent,
                        event.index.map(|i| i as usize),
                    )
                });
                let notice = crate::tui::ControlNotice {
                    key: crate::tui::ControlNoticeKey {
                        run_id: pump_run_id.clone(),
                        kind: crate::tui::ControlNoticeKind::NeedsAttention,
                        notification_key: crate::exec::control::control_notification_key(
                            &event,
                            child_intercom_target.as_deref(),
                        ),
                    },
                    source: crate::tui::RunSource::Foreground,
                    agent: Some(pump_agent.clone()),
                    step_index: event.index,
                    reason: crate::exec::control::control_event_reason_wire(
                        event
                            .reason
                            .unwrap_or(crate::exec::control::ControlEventReason::Idle),
                    )
                    .to_string(),
                    // pi's `noticeText` (`subagent-executor.ts:519`) — the full rendered body,
                    // built ONCE at raise time and carried on the payload, not re-derived at
                    // delivery.
                    message: crate::exec::control::format_control_notice_message(
                        &event,
                        child_intercom_target.as_deref(),
                    ),
                };
                let live = crate::tui::notices::LiveRunView {
                    current_agent: Some(pump_agent.clone()),
                    current_step_index: event.index,
                    needs_attention: event.to == crate::background::ActivityState::NeedsAttention,
                };
                notices.lock().await.observe_run(pump_run_id.clone(), live);
                crate::tui::notices::ControlNoticeState::handle(
                    &notices,
                    notice,
                    Arc::clone(&notice_sink),
                )
                .await;
            }
        }));

        let sink_tx = tx.clone();
        let sink = crate::exec::control::ControlEventSink::new(move |event| {
            // (1) refresh the live control entry's activity state. Done SYNCHRONOUSLY, on the drive
            // loop's own thread, so the nested-control inbox listener and the notice pump both see
            // transitions in raise order (this is the map `resolve_nested_control_request` reads).
            {
                let mut controls = foreground_controls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = controls.get_mut(run_id.as_str()) {
                    // WORKFLOW_6 §1.2 — fold telemetry onto the CHILD and sync the entry's
                    // current-child view up from it, rather than writing the entry's fields
                    // directly. `entry.current_tool`/`current_path`/`turn_count`/`tool_count`/
                    // `tokens` (`fleet.ts:252-255,399-404`) and `entry.updated_at` (the
                    // FleetView's newest-first sort key, `fleet.ts:142`) end up identical to the
                    // pre-WORKFLOW_6 direct writes while there is one child; correct once there is
                    // more than one. `None` on an event never clobbers a value a previous event
                    // supplied — a control event reports what it observed, not a full snapshot —
                    // which `update_foreground_child` preserves verbatim. A cyrup foreground SINGLE
                    // run's only child is always flat index 0; `event.index` is honoured anyway so
                    // a future PARALLEL/CHAIN control registration needs no change here.
                    let child_index = event.index.map(|i| i as usize).unwrap_or(0);
                    crate::extension::executor::foreground_control::update_foreground_child(
                        entry,
                        child_index,
                        event,
                    );
                }
            }
            // (3) the `notifyChannels.includes("event")` CHANNEL gate (`:521`). `shouldNotifyControlEvent`
            // already ran one layer down. Note the ordering matters for parity: pi computes
            // `childIntercomTarget`/`noticeText` BEFORE this gate, but both are pure, so evaluating
            // the gate first is observationally identical and avoids the render on the dropped path.
            if !config
                .notify_channels
                .contains(&crate::registration::ControlNotificationChannel::Event)
            {
                return;
            }
            // (4) pi `handleSubagentControlNotice`'s `active_long_running` early return
            // (`control-notices.ts:50`).
            if event.event_type == crate::registration::ControlEventType::ActiveLongRunning {
                return;
            }
            // (5) the herdr status bridge's FOREGROUND attention edge (pi `herdr-status.ts:290`).
            //
            // Placed HERE — after the channel gate at (3) and after the `ActiveLongRunning` early
            // return at (4) — because those two gates are what decide whether this transition is
            // a NOTICE at all, and the sidebar must say the same thing the notice pump says.
            //
            // `raise_attention` de-duplicates a run already raised, so a repeated notice never
            // relabels the pane. The message is the REASON TOKEN — an enum's wire spelling — and
            // never `event.message`, which interpolates the CHILD'S OWN OUTPUT: `crate::herdr`'s
            // label rules forbid putting a child's text on a pane record herdr shows to whoever
            // can see the workspace.
            //
            // Without this, a foreground run reaches the bridge only through `sync_fleet`'s
            // background projection at turn boundaries — so the pane would go amber some seconds
            // after the human was already being waited on, which is precisely the latency this
            // feature exists to remove.
            if let Some(bridge) = crate::herdr::bridge() {
                let run = crate::background::RunId::from_token(event.run_id.as_str());
                match event.event_type {
                    crate::registration::ControlEventType::NeedsAttention => bridge
                        .raise_attention(
                            &run,
                            event
                                .reason
                                .map(crate::exec::control::control_event_reason_wire),
                        ),
                    crate::registration::ControlEventType::ActiveLongRunning => {
                        // Unreachable: (4) returned above. Kept as an explicit arm rather than a
                        // wildcard so a third `ControlEventType` is a compile error here, not a
                        // silently un-cleared pane.
                        bridge.clear_attention(&run);
                    }
                }
            }
            // (6) ordered hand-off. A closed channel (pump already gone) drops the notice, which is
            // the same outcome pi's own fire-and-forget `setTimeout` has once its state is torn down.
            let _ = sink_tx.send(ForegroundControlPumpMsg::Event(Box::new(event.clone())));
        });

        ForegroundControlNotifier { sink, tx }
    }

    /// Construct an executor whose control notices are delivered to `sink` instead of the default
    /// host-services/logging pair — the seam a test uses to capture what the notice pipeline
    /// actually delivered. Mirrors [`Self::with_completion_sink`]'s precedence exactly.
    #[must_use]
    pub fn with_control_notice_sink(sink: Arc<dyn crate::tui::notices::ControlNoticeSink>) -> Self {
        Self {
            control_notice_sink_override: Some(sink),
            ..Self::new()
        }
    }

    /// Override the control-notice debounce window (production: 1000ms, pi's
    /// `foregroundDelayMs ?? 1000`). Test-facing, so a notice-delivery assertion need not sleep out
    /// the full production window; `SubagentExecutor` otherwise always uses the production value.
    pub async fn set_control_notice_debounce(&self, debounce: std::time::Duration) {
        let mut guard = self.notice_state().lock().await;
        *guard = crate::tui::notices::ControlNoticeState::with_debounce(debounce);
    }

    /// Install (or reinstall) the background-completion watcher (C6) over this cwd's `ResultsDir`
    /// (`notify.ts` + `result-watcher.ts`): ensure the results directory exists, attach a real
    /// filesystem watch, and drain freshly-completed runs into this executor's completion sink,
    /// deleting each result file after its notification is delivered (R-SA-099). Idempotent —
    /// reinstalling replaces (and tears down) any prior session's watcher. Best-effort: a failure to
    /// create the results dir or attach the watch degrades to "no completion notifications this
    /// session" rather than failing session start.
    pub async fn install_completion_watcher(&self, cwd: &Path) {
        let config = self.config_snapshot().await;
        // SUBA-017 — pi `resolveCompletionBatchConfig(config.completionBatch)` (`notify.ts:692`),
        // resolved per install so "changes apply on the next session start" (upstream
        // `docs/configuration.md`) falls out of the per-`SessionStart` reinstall.
        let batch = crate::background::watch::resolve_completion_batch_config(
            config.completion_batch.as_ref(),
        );
        let roots = config.roots;
        // The identity pair that decides which completions this instance may consume — ONE handle,
        // shared (clones share state) by the watcher and the batching sink, which re-checks it per
        // member when a held group is emitted (pi `notify.ts:708-721`).
        //
        // `results_dir` is per-cwd, so every concurrent cyrup instance in this directory sees
        // every other's results; ownership is what separates them. The session comes from the
        // live host services and the owner id is this PROCESS's, minted once
        // (`identity::current_completion_owner_id`).
        //
        // Re-installing on a later `SessionStart` overwrites `self.completion_watcher` below,
        // and `CompletionWatcherHandle::drop` aborts the previous drain task — which is
        // cyrup's structural equivalent of pi's `deliveryEpoch` lease
        // (`result-watcher.ts:232-236`): the old watcher cannot deliver against a stale
        // identity because it no longer exists.
        let ownership = crate::background::delivery::ResultDeliveryOwnership::new(
            crate::identity::SessionId::parse_opt(self.current_session_id().as_deref()),
            Some(crate::identity::current_completion_owner_id()),
        );
        let results_dir = default_results_dir_in(&roots, cwd);
        if crate::background::ensure_accessible_dir(&results_dir)
            .await
            .is_err()
        {
            return;
        }
        // SUBA-056 — point the consumed-payload store's DURABLE mirror at the same directory the
        // watcher is about to be installed over, so every completion this session observes is
        // written to `<results_dir>/completion-replay/` before its payload is unlinked. Overwriting
        // rather than write-once is deliberate: this method re-runs on every `SessionStart`, and a
        // later session may have a different cwd.
        self.wait_completions().set_replay_dir(results_dir.clone());
        let sweep_dir = results_dir.clone();
        match crate::background::watch::install_completion_watcher_with_observer(
            results_dir,
            // ASYNC_NOTIFY_BUG_REPORT F3.5 — the EFFECTIVE sink (a test's `with_completion_sink`
            // override included) wrapped in the inline-answer decorator, so a completion whose
            // value a live `wait` already put in the transcript is suppressed — and its payload
            // consumed against the decorator's receipt — instead of injected twice. With no wait
            // ever claiming, the decorator is a transparent pass-through, so the inner sink's
            // behaviour (including a test override's) is unchanged.
            Arc::new(crate::background::watch::InlineAnsweredSink::new(
                self.effective_completion_sink(batch, ownership.clone()),
                self.inline_answers(),
            )),
            // SUBA-034: pi's async-complete EVENT has several independent listeners
            // (`extension/index.ts:648-659` @v0.43.0 registers three; `wait-subscriptions.ts` adds
            // a FOURTH, which SCOPE_11 landed as the last member below). cyrup's one-observer seam
            // could only model the mission sync, so all four now hang off a
            // `CompositeCompletionObserver` in the same registration order.
            Some(Arc::new(
                crate::background::watch::CompositeCompletionObserver::new(vec![
                    // MUST run first: this is pi's own recording position
                    // (`result-watcher.ts:432-433`, before the unlink), and it must also precede
                    // the completion bus below so a `wait` that wakes on the bus publish finds the
                    // record already there — registering the bus first would let a wait wake, look,
                    // and find nothing (`background::wait_completions::WaitCompletionStore`'s own
                    // doc has the full ordering argument).
                    self.wait_completions(),
                    // pi `asyncCompleteHandler`'s third subscriber (`extension/index.ts:655`):
                    // `syncMissionFromAsyncCompletion(payload)`. A background run that carries a
                    // `mission.json` binding gets its mission reconciled the moment its result file is
                    // observed — including in a LATER process than the one that launched it, which is
                    // the whole reason the binding file exists.
                    Arc::new(MissionSyncCompletionObserver {
                        async_root: default_async_root_in(&roots, cwd),
                    }),
                    // SUBA-034: the wake-up every in-flight `wait` is selecting on.
                    Arc::new(self.completion_bus.clone()),
                    // PB-8 §4.5 — pi's `pi.events.emit(SUBAGENT_ASYNC_COMPLETE_EVENT, …)`
                    // (`result-watcher.ts:589` @v0.68.0), which upstream gets for free because its
                    // completion signal IS an event-bus emit. cyrup's fan-out is this composite,
                    // so the INTER-EXTENSION half has to be a member of it — and without this
                    // member a host that delegated work through the RPC bridge would have to poll
                    // `status` in a loop to learn a child finished, and `pingData`'s
                    // `events.asyncComplete` advertisement would be a lie.
                    //
                    // Position: after the store (member #1, which must stay first) and before the
                    // wait-subscription reconciler (which must stay last). Nothing here reads or
                    // writes state the other members touch, so its place among the middle members
                    // is not load-bearing. It shares the executor's OWN late-bound host-services
                    // slot rather than a snapshot, so a watcher reinstalled on a later
                    // `SessionStart` publishes onto whatever backend is bound by then.
                    Arc::new(
                        crate::background::watch::BusAnnouncingCompletionObserver::new(
                            Arc::clone(&self.host_services),
                        ),
                    ),
                    // VL-S4 — pi's `emitProcessTerminalEvent`
                    // (`async-execution.ts:666-672` @v0.68.0), whose subscriber
                    // (`extension/index.ts:897-900`) refreshes the active-async capacity and the
                    // fleet on the strength of it. Upstream emits from the launcher, on the
                    // runner's `close`; cyrup's runner is detached and finalizes its own proof, so
                    // the parent's first in-process edge after that write is this fan-out. Without
                    // this member `pingData`'s `events.processTerminal` would name a topic nothing
                    // publishes.
                    //
                    // Position: after the bus announcer, so a subscriber that reacts to both sees
                    // the completion before the proof — the proof is the second, narrower fact,
                    // and a consumer that refreshes capacity on it should be refreshing over a
                    // completion it has already been told about.
                    Arc::new(
                        crate::background::watch::ProcessTerminalAnnouncingCompletionObserver::new(
                            default_async_root_in(&roots, cwd),
                            Arc::clone(&self.host_services),
                        ),
                    ),
                    // SCOPE_11: pi's FOURTH listener (`wait-subscriptions.ts`'s own
                    // `pi.events.on(SUBAGENT_ASYNC_COMPLETE_EVENT, reconcile)`, `:285`).
                    //
                    // MUST run LAST, and for the mirror image of why the store runs first: a
                    // subscription reconciling here reads the completion back through the
                    // three-rung reader, whose FIRST rung is the record member #1 writes. Register
                    // it earlier and every fired subscription falls through to the on-disk rungs
                    // for no reason — or, once the payload is unlinked, to the replay record that
                    // may not have been written yet.
                    Arc::new(
                        crate::extension::executor::wait_subscriptions::WaitSubscriptionCompletionObserver::new(
                            self.wait_subscription_slot(),
                        ),
                    ),
                ]),
            )),
            // The identity pair — see `ownership` above.
            ownership,
        ) {
            Ok(handle) => {
                *self.completion_watcher.lock().await = Some(handle);
                // pi `extension/index.ts:445-452` — the retention timer is armed right after the
                // watcher, and only when the watcher actually installed: a degraded install has no
                // session to sweep for.
                //
                // SCOPE_14 — the same arming point gains a THIRD stage: the async-root reaper.
                // It is armed here, and only here, for the same reason the first two are: the
                // reaper exists to serve a session's own working directory, and a degraded install
                // has no session to sweep for. The two registries are handed over as HANDLES so the
                // pass reads the live protected set a minute from now rather than a stale snapshot
                // of it.
                let cancel = CancelToken::new();
                let sweep = RetentionSweepHandle {
                    handle: spawn_retention_sweep(
                        sweep_dir,
                        Some(AsyncRetentionSchedule::new(
                            &roots,
                            cwd,
                            Arc::clone(self.tracker()),
                            self.workflow_controller_registry(),
                            // SUBA-016 — the SLOT, resolved at sweep time, so a schedule fired by
                            // a later session is protected too.
                            self.scheduled_run_slot(),
                            cancel.clone(),
                        )),
                        RETENTION_SWEEP_DELAY,
                        ASYNC_RETENTION_SCHEDULE_DELAY,
                    ),
                    cancel,
                };
                if let Some(previous) = self.retention_sweep.lock().await.replace(sweep) {
                    previous.cancel_and_abort();
                }
            }
            Err(_) => {
                // Degrade gracefully: no watcher this session (e.g. the results dir vanished between
                // the ensure above and the watch attach). Completions written later this session
                // simply are not surfaced until a future session re-installs the watch on start.
            }
        }
    }

    /// pi's `agent_end` goal-mission handler (`extension/index.ts:585-601` @v0.43.0): bump the
    /// turn counter, collect every GOAL mission owned by this session that is idle, open and
    /// un-exhausted, and surface each one's continuation notice through the SAME control-notice
    /// pipeline a live run's `needs_attention` uses.
    ///
    /// Best-effort by construction, exactly like upstream's `try`/`catch` around the whole block
    /// (`:597-600` logs and moves on): a failure here must never break the turn that just ended.
    /// Since `36081c57`/#2604 a failure is also scoped to the one goal mission that raised it
    /// (`missions/goal-driver.ts:141-173` @ad11b7ab): it is logged with that mission's id and the
    /// other goal missions still raise their notices.
    /// Returns the number of notices delivered, which is what the tests assert on.
    ///
    /// The notice's `source` is [`crate::tui::RunSource::Goal`] — delivered immediately (there is
    /// no live run for a debounce to re-validate against) but WITHOUT triggering a turn.
    pub async fn raise_goal_continuation_notices(&self, cwd: &Path) -> usize {
        let Some(owner_session_id) = self
            .host_services()
            .and_then(|services| services.session_id())
        else {
            // pi `:587-588`: no session id, no goal scan.
            return 0;
        };
        let turn_id = self
            .goal_turn_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let snapshot = self.config_snapshot().await;
        let location =
            crate::missions::resolve_mission_store_location(cwd, snapshot.missions.as_ref(), None);
        // pi `listRetainedChildren(DIRS.async, ownerSessionId)` (`extension/index.ts:840`
        // @v0.68.0): the retained children of THIS session's workflow runs, so a goal whose latest
        // linked run is a workflow gets the `Resume retained child …` wrapping. Best-effort like
        // the rest of this block — a scan error lists nothing rather than failing the turn.
        let retained: Vec<crate::missions::RetainedChild> =
            crate::background::list_retained_children(
                &default_async_root_in(&snapshot.roots, cwd),
                &default_results_dir_in(&snapshot.roots, cwd),
                Some(&owner_session_id),
            )
            .await
            .unwrap_or_default()
            .iter()
            .map(crate::missions::RetainedChild::from)
            .collect();
        // pi `collectGoalContinuationNotices` (`missions/goal-driver.ts:127-175` @ad11b7ab) scopes
        // a failure to its own mission and reports it through the default `onError` (`:137`), so
        // one damaged goal mission no longer silences the healthy ones' notices.
        let notices = crate::missions::collect_goal_continuation_notices(
            &location,
            &owner_session_id,
            &retained,
            turn_id,
            None,
            None,
        );
        let sink = self.effective_control_notice_sink();
        let delivered = notices.len();
        for notice in notices {
            crate::tui::notices::ControlNoticeState::handle(
                &self.notices,
                crate::tui::ControlNotice {
                    key: crate::tui::ControlNoticeKey {
                        run_id: RunId::from_token(notice.event.run_id.as_str()),
                        kind: crate::tui::ControlNoticeKind::NeedsAttention,
                        notification_key: crate::exec::control::control_notification_key(
                            &notice.event,
                            None,
                        ),
                    },
                    source: crate::tui::RunSource::Goal,
                    agent: Some(notice.event.agent.clone()),
                    step_index: None,
                    reason: crate::exec::control::control_event_reason_wire(
                        notice
                            .event
                            .reason
                            .unwrap_or(crate::exec::control::ControlEventReason::Idle),
                    )
                    .to_string(),
                    message: notice.message,
                },
                Arc::clone(&sink),
            )
            .await;
        }
        delivered
    }

    /// SUBA-187 — pi `resultWatcher.deliverPendingResults` (`extension/index.ts:728` @ad11b7ab):
    /// hand every finished result on disk to the session now, without the poll or batch delay. See
    /// [`crate::background::watch::CompletionWatcherHandle::deliver_pending_results`]. A no-op when
    /// no watcher is installed. The watcher lock is released before the wait, so a session switch
    /// is never held up by it.
    pub async fn deliver_pending_results(&self) {
        let delivery = self
            .completion_watcher
            .lock()
            .await
            .as_ref()
            .map(crate::background::watch::CompletionWatcherHandle::deliver_pending_results);
        if let Some(delivery) = delivery {
            delivery.await;
        }
    }

    /// Tear down this session's completion watcher (pi `session_shutdown`'s `stopResultWatcher()`,
    /// `extension/index.ts:656`): drop the held [`crate::background::watch::CompletionWatcherHandle`],
    /// whose `Drop` impl aborts the drain task and releases the filesystem watch. A no-op if no
    /// watcher was ever installed (headless / a degraded install, `install_completion_watcher`'s own
    /// best-effort failure path).
    pub async fn stop_completion_watcher(&self) {
        *self.completion_watcher.lock().await = None;
        // pi `clearTimeout(resultIndexCleanupTimer)` (`extension/index.ts:1044`): the sweep exists
        // to serve the watcher, so it goes down with it rather than firing into a torn-down
        // session's directory half a minute later.
        //
        // With the async-retention stage this abort can now land MID-PASS, after a rename and
        // before the `remove_dir_all`. That is safe by construction — `.deleting-run-*` plus its
        // marker IS the designed intermediate state, and the next pass in this scope completes it
        // (`async_retention::sweep`'s crash-safety table). It is also the reason that pass must
        // never sleep inside itself: a pass parked between batches would be killed here by every
        // session that ends inside the window.
        if let Some(sweep) = self.retention_sweep.lock().await.take() {
            sweep.cancel_and_abort();
        }
    }
}

/// pi's `resultIndexCleanupTimer` delay (`extension/index.ts:451`) — 30 s after install.
const RETENTION_SWEEP_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

/// pi `ASYNC_RETENTION_DELAY_MS` (`runs/background/async-retention.ts:16`) as pi itself uses it:
/// `extension/index.ts:613`'s one-shot post-activation `setTimeout`, 60 s after install — NOT an
/// inter-batch pause (nothing in `async-retention.ts` reads the constant at all).
const ASYNC_RETENTION_SCHEDULE_DELAY: std::time::Duration = std::time::Duration::from_secs(60);

/// pi's `resultIndexCleanupTimer` (`extension/index.ts:445-452`) — a one-shot, detached,
/// best-effort retention sweep `delay` after the completion watcher is installed.
///
/// # Why delayed and detached, rather than at install or on an interval
///
/// Upstream's `unref` (`:452`) is the point: the sweep must never hold the process open and must
/// never sit in front of session start. `tokio::spawn` + `sleep` is the direct analog — a detached
/// task the runtime abandons at shutdown, so a session that ends inside the delay simply never
/// sweeps, exactly as an `unref`'d timer behaves. Its `JoinHandle` is retained by the caller only
/// so a re-install can `abort` the previous one (upstream's `clearTimeout` at `:1044`); nothing
/// awaits it.
///
/// # Two sweeps, one schedule
///
/// * [`crate::background::result_index::cleanup_result_indexes`] at
///   [`crate::background::result_index::DEFAULT_MAX_AGE_MS`] (24 h) — pi `:447`. This is its FIRST
///   call site in cyrup; the index sweep was previously unreachable outside its own tests.
/// * [`crate::background::completion_replay::cleanup_completion_replay_if_due`] (SUBA-056).
///   Upstream drives replay retention only from the write path (`completion-replay.ts:207`) and
///   cyrup keeps that too; this schedule is the SECOND driver because the write path only fires
///   when a completion is DELIVERED — an orchestrator that restarts after its runs completed
///   elsewhere would otherwise never sweep the records those runs left behind. The 60 s throttle
///   makes the overlap free: whichever driver fires first does the work and the other is one map
///   lookup.
///
/// `max_age_ms` for the replay sweep is [`crate::background::watch::DEDUP_TTL`], the same value
/// every record is written with, so a record's `expires_at` and its archive's age-out coincide.
///
/// `delay` is a parameter rather than a constant read inside so the sweep's BODY can be exercised
/// without a test sleeping out the production window; production has exactly one caller and it
/// passes [`RETENTION_SWEEP_DELAY`].
pub(crate) fn spawn_retention_sweep(
    results_dir: std::path::PathBuf,
    async_retention: Option<AsyncRetentionSchedule>,
    delay: std::time::Duration,
    async_delay: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        match crate::background::result_index::cleanup_result_indexes(
            &results_dir,
            crate::time::now_epoch_millis(),
            crate::background::result_index::DEFAULT_MAX_AGE_MS,
        )
        .await
        {
            Ok(removed) if removed > 0 => {
                tracing::debug!(removed, "swept stale subagent result indexes");
            }
            Ok(_) => {}
            // pi `:449` logs and moves on; a retention failure must never be louder than the work
            // it was cleaning up after.
            Err(error) => {
                tracing::warn!(%error, "Failed to clean stale subagent result indexes");
            }
        }
        crate::background::completion_replay::cleanup_completion_replay_if_due(
            &results_dir,
            crate::time::now_epoch_millis(),
            crate::background::watch::DEDUP_TTL
                .as_millis()
                .try_into()
                .unwrap_or(i64::MAX),
            crate::background::completion_replay::CLEANUP_INTERVAL_MS,
        )
        .await;

        // Stage 3. `saturating_sub` rather than a second full sleep, so the async pass begins one
        // whole `async_delay` after INSTALL no matter how long stages 1-2 took — which is what
        // makes the stagger a property of the schedule rather than of the machine.
        let Some(schedule) = async_retention else {
            return;
        };
        tokio::time::sleep(async_delay.saturating_sub(delay)).await;
        let report = schedule.run_pass().await;
        tracing::debug!(
            acquired = report.acquired,
            scanned = report.scanned,
            deleted_runs = report.deleted_runs,
            reaped_tombstones = report.reaped_tombstones,
            repaired_runs = report.repaired_runs,
            errors = report.errors.len(),
            "swept retained async subagent run state"
        );
    })
}

/// Everything the async-retention stage needs, owned, because it runs a minute after the call site
/// that built it and holds no `&self`.
///
/// The two registries are HANDLES and not snapshots, deliberately: a protected-run set captured at
/// install time would protect the runs that were live a minute ago and leave every run launched
/// since unprotected — which is exactly the reap this stage must never perform. [`Self::protected_run_ids`]
/// reads both at sweep time instead.
pub(crate) struct AsyncRetentionSchedule {
    /// `<temp_root>/async/<cwd_key>` — the tree the pass reaps.
    async_root: std::path::PathBuf,
    /// `<temp_root>/results/<cwd_key>` — read for the pass's liveness guards, never written by it.
    results_dir: std::path::PathBuf,
    /// `<run_scratch>/wait-subscriptions/<cwd_key>` — the fail-closed fourth guard, which must see
    /// ANOTHER instance's subscriptions and therefore reads the directory rather than this
    /// session's in-memory set.
    wait_subscriptions_dir: std::path::PathBuf,
    /// pi `state.asyncJobs` (`extension/index.ts:605`) — this process's live background jobs.
    tracker: Arc<crate::background::tracker::JobTracker>,
    /// pi `state.workflowControllers?.keys()` (`extension/index.ts:605`) — the live workflow
    /// shells this process is driving.
    workflow_controllers:
        crate::extension::executor::workflow_controllers::WorkflowControllerRegistry,
    /// SUBA-016 — pi `scheduledRunManager.referencedAsyncRunIds()` (`extension/index.ts:612`),
    /// upstream's THIRD protected source. A SLOT, not a manager: the manager is rebuilt on every
    /// `SessionStart` edge and this stage outlives one, so a captured handle would protect the
    /// schedules of a session that has already ended.
    scheduled_runs: crate::background::scheduled_runs::ScheduledRunSlot,
    /// Fired by [`SubagentExecutor::stop_completion_watcher`] before it aborts the task, so a
    /// teardown that lands mid-pass gets a clean stop at the next checkpoint.
    cancel: CancelToken,
}

impl AsyncRetentionSchedule {
    /// Assemble the stage from the same `(roots, cwd)` pair `install_completion_watcher` already
    /// holds. Every path comes from the one place that owns it — never re-derived by string
    /// arithmetic, which is what `artifact_roots.rs`'s own C7 note warns about.
    pub(crate) fn new(
        roots: &crate::paths::Roots,
        cwd: &Path,
        tracker: Arc<crate::background::tracker::JobTracker>,
        workflow_controllers: crate::extension::executor::workflow_controllers::WorkflowControllerRegistry,
        scheduled_runs: crate::background::scheduled_runs::ScheduledRunSlot,
        cancel: CancelToken,
    ) -> Self {
        Self {
            async_root: default_async_root_in(roots, cwd),
            results_dir: default_results_dir_in(roots, cwd),
            wait_subscriptions_dir: crate::background::wait_subscriptions_dir_in(roots, cwd),
            tracker,
            workflow_controllers,
            scheduled_runs,
            cancel,
        }
    }

    /// pi `extension/index.ts:604-608`'s `protectedRunIds`, read at SWEEP time.
    ///
    /// ALL THREE of upstream's sources since SUBA-016: the tracked async jobs, the live workflow
    /// controllers, and every async run this project's schedules still reference
    /// ([`crate::background::scheduled_runs::ScheduledRunManager::referenced_async_run_ids`]).
    /// The third used to be recorded as a `[CYRUP-DELTA]` with no analogue; it has one now, and
    /// without it a reaped run directory would leave `schedule.delete`'s active-run guard unable
    /// to confirm the run ended.
    ///
    /// **No state filter**, matching upstream's bare `state.asyncJobs.keys()`: a TERMINAL but
    /// still-tracked job is protected too, because the point is "this process still has a handle on
    /// it", not "it is still running".
    ///
    /// Both locks are short, synchronous and released before this returns, so the owned set can
    /// then be carried across the pass's `.await`s — the shape `completion_replay::retention`
    /// already uses, and the reason this crate never holds a `std::sync::MutexGuard` across an
    /// await.
    async fn protected_run_ids(&self) -> std::collections::BTreeSet<RunId> {
        let mut ids: std::collections::BTreeSet<RunId> = self
            .tracker
            .snapshot()
            .into_iter()
            .map(|job| job.run_id)
            .collect();
        ids.extend(
            crate::extension::executor::workflow_controllers::registry_live_workflow_run_ids(
                &self.workflow_controllers,
            ),
        );
        // The manager is resolved here, at sweep time, and the guard is dropped before the await.
        let manager = self
            .scheduled_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(manager) = manager {
            ids.extend(manager.referenced_async_run_ids().await);
        }
        ids
    }

    /// One bounded pass, on the production policy.
    async fn run_pass(&self) -> crate::background::async_retention::AsyncRetentionResult {
        let protected = self.protected_run_ids().await;
        let maintenance_root =
            crate::background::async_retention::maintenance_root(&self.async_root);
        let identity = crate::background::async_retention::RetentionLockIdentity::current();
        let options = crate::background::async_retention::AsyncRetentionOptions {
            cancel: Some(&self.cancel),
            ..crate::background::async_retention::AsyncRetentionOptions::new(
                &self.async_root,
                &self.results_dir,
                &self.wait_subscriptions_dir,
                &maintenance_root,
                &protected,
                &identity,
                crate::time::now_epoch_millis(),
            )
        };
        crate::background::async_retention::cleanup_async_retention(&options).await
    }
}

/// The retention sweep task plus the token that stops it cleanly.
///
/// `abort()` alone drops the future wherever it happens to be — which stage 3 is designed to
/// survive (an aborted pass leaves a `.deleting-run-*` tombstone and its marker, the designed
/// intermediate state the next pass completes) but need not suffer. Firing the token first gives
/// the in-flight pass a checkpoint to stop at, record `cancelled`, release its lock and write its
/// maintenance line; the `abort` then bounds how long that is allowed to take.
pub(crate) struct RetentionSweepHandle {
    handle: tokio::task::JoinHandle<()>,
    cancel: CancelToken,
}

impl RetentionSweepHandle {
    /// pi `clearTimeout(resultIndexCleanupTimer)` (`extension/index.ts:1044`) — cancel, then abort.
    pub(crate) fn cancel_and_abort(self) {
        self.cancel.cancel();
        self.handle.abort();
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
    use crate::extension::testsupport::FixedSessionIdHost;
    use crate::extension::testsupport::arm_scoped_missions;
    use crate::extension::testsupport::scoped_missions;

    /// SUBTASK4 — the retention schedule. Two halves, because both were missing:
    ///
    /// * the SWEEP itself. `cleanup_result_indexes` had no call site anywhere outside its own
    ///   `#[cfg(test)]` module before this — cyrup's index retention was dead code — and the replay
    ///   sweep is new. Driven here with a zero delay so the assertion is about the body, not about
    ///   sleeping out the production window.
    /// * the SCHEDULE. Installing the watcher must arm it, tearing the watcher down must cancel it
    ///   (pi's `clearTimeout`, `extension/index.ts:1044`), and the same install must point the
    ///   consumed-payload store's durable mirror at the same directory — without that last step the
    ///   whole replay tier is inert in production no matter how well it works in isolation.
    #[tokio::test]
    async fn the_retention_sweep_is_scheduled_after_the_watcher_installs() {
        use crate::background::RunId;
        use crate::background::completion_replay::{
            CompletionReplayWrite, completion_replay_path, write_completion_replay,
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let results_dir = tmp.path().join("results");

        // An index entry that cannot be parsed — removed with no age check
        // (`result_index/retention.rs`'s `should_remove`), which is what lets this assert without
        // back-dating an mtime. `result-index` is `result_index/paths.rs`'s `RESULT_INDEX_DIR`.
        let corrupt_index = results_dir.join("result-index").join("corrupt.json");
        tokio::fs::create_dir_all(corrupt_index.parent().expect("parent"))
            .await
            .expect("mkdir");
        tokio::fs::write(&corrupt_index, b"{not json".as_slice())
            .await
            .expect("write");

        // An already-expired replay record: the sweep's second half.
        let run = RunId::from_token("r1");
        let session = crate::identity::SessionId::parse("s1").expect("non-empty");
        write_completion_replay(&CompletionReplayWrite {
            results_dir: &results_dir,
            run_id: &run,
            session_id: &session,
            completion: &crate::background::wait_completions::WaitCompletion {
                run_id: "r1".to_string(),
                ..Default::default()
            },
            data: &serde_json::json!({}),
            now: crate::time::now_epoch_millis() - 1_000_000,
            ttl_ms: 1,
        })
        .await
        .expect("write replay");
        let replay = completion_replay_path(&results_dir, &run);
        assert!(replay.exists() && corrupt_index.exists());

        // Stages 1-2 in isolation (`None` = no async stage): this half of the test is about the
        // index/replay bodies, and stage 3 has its own tests below, which drive it through the same
        // function with a real schedule.
        spawn_retention_sweep(
            results_dir.clone(),
            None,
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
        )
        .await
        .expect("the sweep task runs to completion");
        assert!(
            !corrupt_index.exists(),
            "cleanup_result_indexes finally has a caller"
        );
        assert!(
            !replay.exists(),
            "and the expired replay record is swept too"
        );

        // The schedule, end to end through the real install path.
        let roots = crate::paths::Roots::sandboxed(tmp.path());
        let cwd = tmp.path().join("project");
        tokio::fs::create_dir_all(&cwd).await.expect("mkdir cwd");
        let executor =
            SubagentExecutor::with_config(crate::registration::SubagentExtensionConfig {
                roots: roots.clone(),
                ..Default::default()
            });
        executor.install_completion_watcher(&cwd).await;

        assert!(
            executor.retention_sweep.lock().await.is_some(),
            "installing the watcher arms the sweep"
        );
        assert_eq!(
            executor.wait_completions().replay_dir(),
            Some(default_results_dir_in(&roots, &cwd)),
            "and points the durable mirror at the directory the watcher watches"
        );

        executor.stop_completion_watcher().await;
        assert!(
            executor.retention_sweep.lock().await.is_none(),
            "tearing the watcher down cancels it (pi `clearTimeout`, `extension/index.ts:1044`)"
        );
    }

    // ---------------------------------------------------------------------------------------
    // SCOPE_14 — the async-retention stage: it is armed by the real install, it is staggered
    // behind the first two, and the live registries it protects against are read at SWEEP time.
    // ---------------------------------------------------------------------------------------

    /// 60 days — past `ASYNC_RETENTION_MS`, so these runs are reapable on the DEFAULT policy.
    const RETENTION_TEST_AGE_MS: i64 = 60 * 24 * 60 * 60 * 1000;

    /// A terminal run directory old enough to reap, under a real async root.
    ///
    /// Both mtimes are backdated as well as the recorded timestamps, because `statusTimestamp`
    /// takes the MAX of the logical field and both mtimes — a freshly created directory would make
    /// the run `recent` however old its `ended_at` said it was.
    async fn seed_reapable_run(async_root: &Path, token: &str) -> std::path::PathBuf {
        let at = crate::time::now_epoch_millis() - RETENTION_TEST_AGE_MS;
        let dir = async_root.join(token);
        tokio::fs::create_dir_all(&dir)
            .await
            .expect("mkdir run dir");
        let mut status = crate::background::RunStatus::queued(
            RunId::from_token(token.to_string()),
            crate::background::RunMode::Single,
            None,
        );
        status.state = crate::background::RunState::Complete;
        status.started_at = at;
        status.last_update = at;
        status.ended_at = Some(at);
        let status_path = dir.join("status.json");
        tokio::fs::write(
            &status_path,
            serde_json::to_vec(&status).expect("serialize status"),
        )
        .await
        .expect("write status");
        let stamp = filetime::FileTime::from_unix_time(at / 1000, 0);
        filetime::set_file_mtime(&status_path, stamp).expect("backdate status.json");
        filetime::set_file_mtime(&dir, stamp).expect("backdate run dir");
        dir
    }

    /// Let every already-spawned task reach its next `.await` WITHOUT parking the runtime, so a
    /// paused clock cannot auto-advance while we are looking.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    /// Spin on ready work only — never a `sleep` — until `ready` holds. On a paused clock this is
    /// the one way to wait for real filesystem work without letting virtual time run away.
    async fn spin_until(mut ready: impl FnMut() -> bool) -> bool {
        for _ in 0..200_000 {
            if ready() {
                return true;
            }
            tokio::task::yield_now().await;
        }
        ready()
    }

    fn empty_workflow_registry()
    -> crate::extension::executor::workflow_controllers::WorkflowControllerRegistry {
        Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()))
    }

    /// SUBTASK3 — the three cleanup stages share one task and are staggered 30 s / 30 s / 60 s.
    ///
    /// Sequential stages in one task cannot overlap by construction; what the third adds is a LATER
    /// START, which is upstream's own choice (`extension/index.ts:451` arms the index/replay sweep
    /// at 30 s, `:613` the async pass at 60 s). Asserted against a virtual clock: at 31 s the first
    /// two have done their work and the third has not started; at 61 s it has.
    #[tokio::test(start_paused = true)]
    async fn the_three_cleanup_jobs_are_staggered() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let roots = crate::paths::Roots::sandboxed(tmp.path());
        let cwd = tmp.path().join("project");
        tokio::fs::create_dir_all(&cwd).await.expect("mkdir cwd");
        let results_dir = default_results_dir_in(&roots, &cwd);
        let async_root = default_async_root_in(&roots, &cwd);
        tokio::fs::create_dir_all(&async_root)
            .await
            .expect("mkdir async root");

        // Stage 1's observable effect: an unparseable index entry, removed with no age check.
        let corrupt_index = results_dir.join("result-index").join("corrupt.json");
        tokio::fs::create_dir_all(corrupt_index.parent().expect("parent"))
            .await
            .expect("mkdir");
        tokio::fs::write(&corrupt_index, b"{not json".as_slice())
            .await
            .expect("write");

        // Stage 3's observable effects: a reapable orphan, and the maintenance line every pass
        // writes whether or not it deletes anything.
        let orphan = seed_reapable_run(&async_root, "orphan").await;
        let maintenance_log = crate::background::async_retention::maintenance_log_path(
            &crate::background::async_retention::maintenance_root(&async_root),
        );

        let handle = spawn_retention_sweep(
            results_dir.clone(),
            Some(AsyncRetentionSchedule::new(
                &roots,
                &cwd,
                Arc::new(crate::background::tracker::JobTracker::new()),
                empty_workflow_registry(),
                Arc::new(std::sync::Mutex::new(None)),
                CancelToken::new(),
            )),
            RETENTION_SWEEP_DELAY,
            ASYNC_RETENTION_SCHEDULE_DELAY,
        );

        // Let the task register its FIRST timer before moving the clock — advancing first would
        // make its `sleep` deadline relative to the already-advanced now.
        settle().await;
        tokio::time::advance(std::time::Duration::from_secs(31)).await;
        assert!(
            spin_until(|| !corrupt_index.exists()).await,
            "stages 1-2 fire at RETENTION_SWEEP_DELAY"
        );
        assert!(
            !maintenance_log.exists(),
            "and stage 3 has NOT started 31 s in — it is armed for 60 s"
        );
        assert!(orphan.exists());

        tokio::time::advance(std::time::Duration::from_secs(30)).await;
        handle.await.expect("the sweep task runs to completion");

        assert!(
            maintenance_log.exists(),
            "stage 3 fires one whole ASYNC_RETENTION_SCHEDULE_DELAY after install"
        );
        assert!(!orphan.exists(), "and it reaps the orphan it was armed for");
    }

    /// SUBTASK3 — the same schedule, reached through the REAL install and torn down by the real
    /// teardown. Extends `the_retention_sweep_is_scheduled_after_the_watcher_installs` with the
    /// async stage's own effect: without this the stage could be perfectly correct and still never
    /// run in production.
    #[tokio::test(start_paused = true)]
    async fn the_async_retention_pass_is_armed_by_the_watcher_install_and_cancelled_by_teardown() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let roots = crate::paths::Roots::sandboxed(tmp.path());
        let cwd = tmp.path().join("project");
        tokio::fs::create_dir_all(&cwd).await.expect("mkdir cwd");
        let async_root = default_async_root_in(&roots, &cwd);
        tokio::fs::create_dir_all(&async_root)
            .await
            .expect("mkdir async root");
        let orphan = seed_reapable_run(&async_root, "orphan").await;
        let maintenance_log = crate::background::async_retention::maintenance_log_path(
            &crate::background::async_retention::maintenance_root(&async_root),
        );

        let executor =
            SubagentExecutor::with_config(crate::registration::SubagentExtensionConfig {
                roots: roots.clone(),
                ..Default::default()
            });
        executor.install_completion_watcher(&cwd).await;
        assert!(
            executor.retention_sweep.lock().await.is_some(),
            "installing the watcher arms the sweep"
        );

        // Await the sweep task ITSELF, in place in the slot the install filled.
        //
        // # The flake this replaced, and why it was a test defect
        //
        // This used to poll `maintenance_log.exists()` inside `for _ in 0..600 { advance(1s);
        // settle(); }`. Every term of that is a budget, not a condition: `settle` is sixteen
        // `yield_now`s, so the loop's whole allowance was 9_600 yields of a current-thread
        // runtime. A `yield_now` does NOT wait for anything — a task parked on a `tokio::fs`
        // completion is simply skipped — so the entire budget could be spent in well under a
        // millisecond of wall time while stage 3's real filesystem work (lock acquire, run scan,
        // rename, `remove_dir_all`, log append) was still in flight on a blocking pool that a
        // full-suite run has saturated. Then `armed` was false and the test reported
        // "the install really did arm the async-retention pass" — a false negative about the
        // PRODUCTION invariant, caused entirely by the harness. That is the 4998/1 signature.
        //
        // The budget was not a margin. Instrumenting the old loop to report the iterations it
        // consumed, on this 4-core box:
        //
        // * idle, test alone: 83 of 600;
        // * with 8 spinners against 4 cores: 158, 166, 269, 377, 452 of 600;
        // * inside `--lib -- --test-threads=48`: 68, 72, 87, 120, 129, 133, 154, 206, 288, 444,
        //   and once **600 of 600 with `armed=false`** — the budget fully spent while the pass was
        //   still landing. So the ceiling is reachable in the exact conditions that produced the
        //   bad baseline, 1-in-11 in that sample, which is why it also passed in isolation every
        //   time it was ever checked.
        //
        // Capping the loop at 62 (below the 83 an idle run needs) made the old shape fail
        // deterministically with that same sentence while the production arming was perfectly
        // intact — the harness had simply stopped waiting. That is the whole bug.
        //
        // # Why awaiting the handle is deterministic
        //
        // `tokio::task::JoinHandle` is `Unpin` and implements `Future`, so `(&mut sweep.handle)`
        // can be awaited WITHOUT taking the handle out of `executor.retention_sweep` — which
        // matters, because the teardown half of this test needs the slot still occupied. The await
        // completes exactly when the sweep task returns, so:
        //
        // * there is no iteration budget to exhaust and no deadline to miss — load makes this
        //   slower, never red;
        // * `start_paused` auto-advances the clock whenever the runtime has nothing to do but wait
        //   on timers, which is precisely the state the two staggered `sleep`s leave it in, so the
        //   30 s and 60 s deadlines are supplied by the runtime rather than counted out by hand;
        // * the assertions below observe a FINISHED pass, so they are not racing it. The previous
        //   shape read `maintenance_log.exists()` as a proxy for "the pass is done", which is only
        //   sound because `cleanup_async_retention` appends the log last
        //   (`async_retention/sweep.rs:253`, after the deletions) — a coupling this no longer
        //   depends on.
        //
        // What is asserted is unchanged: the install armed the pass (the sweep ran its third stage
        // and left both effects), and the teardown cancels it (below).
        {
            let mut slot = executor.retention_sweep.lock().await;
            let sweep = slot
                .as_mut()
                .expect("the install armed the sweep, asserted above");
            (&mut sweep.handle)
                .await
                .expect("the armed sweep task runs to completion");
        }
        assert!(
            maintenance_log.exists(),
            "the install really did arm the async-retention pass"
        );
        assert!(
            !orphan.exists(),
            "and it reaped the orphan in this session's own async root"
        );

        executor.stop_completion_watcher().await;
        assert!(
            executor.retention_sweep.lock().await.is_none(),
            "tearing the watcher down cancels it (pi `clearTimeout`, `extension/index.ts:1044`)"
        );
    }

    /// SUBTASK4 — a run the LIVE tracker holds is never reaped, however old it is and whatever its
    /// on-disk state says.
    ///
    /// Driven through `spawn_retention_sweep` with a real `JobTracker`, not through
    /// `cleanup_async_retention`'s `protected_run_ids` argument: the argument was always easy to
    /// satisfy, and what was missing was the wiring that fills it.
    #[tokio::test]
    async fn a_run_tracked_by_the_live_tracker_is_never_reaped() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let roots = crate::paths::Roots::sandboxed(tmp.path());
        let cwd = tmp.path().join("project");
        tokio::fs::create_dir_all(&cwd).await.expect("mkdir cwd");
        let async_root = default_async_root_in(&roots, &cwd);
        let results_dir = default_results_dir_in(&roots, &cwd);
        tokio::fs::create_dir_all(&async_root)
            .await
            .expect("mkdir async root");
        let tracked = seed_reapable_run(&async_root, "tracked").await;
        let free = seed_reapable_run(&async_root, "free").await;

        let run_id = RunId::from_token("tracked".to_string());
        let tracker = Arc::new(crate::background::tracker::JobTracker::new());
        tracker
            .track_restored(
                run_id.clone(),
                crate::background::RunPaths::for_run(&async_root, &results_dir, &run_id),
                0,
            )
            .await;

        spawn_retention_sweep(
            results_dir.clone(),
            Some(AsyncRetentionSchedule::new(
                &roots,
                &cwd,
                Arc::clone(&tracker),
                empty_workflow_registry(),
                Arc::new(std::sync::Mutex::new(None)),
                CancelToken::new(),
            )),
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
        )
        .await
        .expect("the sweep task runs to completion");

        assert!(
            tracked.exists(),
            "a run this process still has a handle on is never a candidate"
        );
        assert!(!free.exists(), "while its unheld neighbour is reaped");

        let line = match crate::background::async_retention::read_last_maintenance_line(
            &crate::background::async_retention::maintenance_root(&async_root),
        )
        .await
        {
            crate::background::async_retention::MaintenanceLogRead::Line(line) => line,
            other => panic!("expected a maintenance line, got {other:?}"),
        };
        assert_eq!(line.skipped.get("runtime-reference").copied(), Some(1));
        tracker.stop_and_clear().await;
    }

    /// SUBTASK4 — and neither is a run held by a live workflow controller, which is the worst case
    /// this stage could produce: a workflow shell's run tree deleted mid-flight.
    #[tokio::test]
    async fn a_live_workflow_controller_protects_its_run_tree() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let roots = crate::paths::Roots::sandboxed(tmp.path());
        let cwd = tmp.path().join("project");
        tokio::fs::create_dir_all(&cwd).await.expect("mkdir cwd");
        let async_root = default_async_root_in(&roots, &cwd);
        tokio::fs::create_dir_all(&async_root)
            .await
            .expect("mkdir async root");
        let driven = seed_reapable_run(&async_root, "driven").await;

        let executor = SubagentExecutor::new();
        executor.register_workflow_controller(
            &RunId::from_token("driven".to_string()),
            CancelToken::new(),
        );

        spawn_retention_sweep(
            default_results_dir_in(&roots, &cwd),
            Some(AsyncRetentionSchedule::new(
                &roots,
                &cwd,
                Arc::new(crate::background::tracker::JobTracker::new()),
                executor.workflow_controller_registry(),
                executor.scheduled_run_slot(),
                CancelToken::new(),
            )),
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
        )
        .await
        .expect("the sweep task runs to completion");

        assert!(driven.exists());
        let line = match crate::background::async_retention::read_last_maintenance_line(
            &crate::background::async_retention::maintenance_root(&async_root),
        )
        .await
        {
            crate::background::async_retention::MaintenanceLogRead::Line(line) => line,
            other => panic!("expected a maintenance line, got {other:?}"),
        };
        assert_eq!(line.skipped.get("runtime-reference").copied(), Some(1));
    }

    /// The protected set is read at SWEEP time, not at ARM time.
    ///
    /// A snapshot taken when the watcher installs would protect the workflows that were live a
    /// minute ago and leave every workflow LAUNCHED SINCE unprotected — the exact reap this stage
    /// must never perform, and the reason `AsyncRetentionSchedule` holds registry handles.
    #[tokio::test]
    async fn the_protected_set_is_read_when_the_pass_runs_not_when_it_is_armed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let roots = crate::paths::Roots::sandboxed(tmp.path());
        let cwd = tmp.path().join("project");
        tokio::fs::create_dir_all(&cwd).await.expect("mkdir cwd");
        let async_root = default_async_root_in(&roots, &cwd);
        tokio::fs::create_dir_all(&async_root)
            .await
            .expect("mkdir async root");
        let late = seed_reapable_run(&async_root, "late").await;

        let executor = SubagentExecutor::new();
        let schedule = AsyncRetentionSchedule::new(
            &roots,
            &cwd,
            Arc::new(crate::background::tracker::JobTracker::new()),
            executor.workflow_controller_registry(),
            executor.scheduled_run_slot(),
            CancelToken::new(),
        );
        // Registered AFTER the schedule was built — i.e. after the arm, before the pass.
        executor.register_workflow_controller(
            &RunId::from_token("late".to_string()),
            CancelToken::new(),
        );

        spawn_retention_sweep(
            default_results_dir_in(&roots, &cwd),
            Some(schedule),
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
        )
        .await
        .expect("the sweep task runs to completion");

        assert!(
            late.exists(),
            "a workflow launched after the sweep was armed must still be protected by it"
        );
    }

    /// T6 parity regression (pi `fanout-child.ts:53-128`): a nested-control "interrupt" request
    /// targeting a run this executor has registered in `foreground_controls` must fire that run's
    /// interrupt token and report success; targeting an unregistered run id must report pi's exact
    /// "is not active in this fanout child" notice rather than silently doing nothing. Pre-fix, no
    /// `foreground_controls` registry existed at all (`resolve_nested_control_request` did not
    /// compile against the pre-fix `SubagentExecutor`), so this is a direct regression proof for the
    /// previously entirely-absent nested-control inbox listener.
    #[tokio::test]
    async fn resolve_nested_control_request_interrupts_a_registered_run_and_rejects_unknown_ones() {
        let executor = SubagentExecutor::new();
        let token = CancelToken::new();
        {
            let mut controls = executor
                .foreground_controls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            controls.insert(
                "run-nested-1".to_string(),
                ForegroundControlEntry {
                    detach: None,
                    interrupt: token.clone(),
                    current_agent: Some("reviewer".to_string()),
                    current_index: Some(0),
                    current_activity_state: None,
                    mode: crate::background::RunMode::Single,
                    description: None,
                    current_tool: None,
                    current_path: None,
                    turn_count: None,
                    tool_count: None,
                    tokens: None,
                    started_at: crate::time::now_epoch_millis(),
                    updated_at: crate::time::now_epoch_millis(),
                    session_id: None,
                    parent_workflow_run_id: None,
                    workflow_key: None,
                    cwd: None,
                    session_name: None,
                    active_children: std::collections::BTreeMap::new(),
                },
            );
        }

        // Unknown target: pi's exact "not active in this fanout child" notice, `ok: false`.
        let unknown_request = crate::spawn::nested_events::NestedControlRequestRecord {
            event_type: "subagent.nested.control-request".to_string(),
            ts: 0,
            root_run_id: "root".to_string(),
            capability_token: "token".to_string(),
            request_id: "req-unknown".to_string(),
            target_run_id: "run-does-not-exist".to_string(),
            action: "interrupt".to_string(),
            message: None,
        };
        let (ok, message) = executor
            .resolve_nested_control_request(&unknown_request)
            .await;
        assert!(!ok);
        assert_eq!(
            message,
            "Nested run run-does-not-exist is not active in this fanout child."
        );

        // Registered target, action=interrupt: fires the SAME token the live run races against.
        assert!(!token.is_cancelled());
        let interrupt_request = crate::spawn::nested_events::NestedControlRequestRecord {
            event_type: "subagent.nested.control-request".to_string(),
            ts: 0,
            root_run_id: "root".to_string(),
            capability_token: "token".to_string(),
            request_id: "req-interrupt".to_string(),
            target_run_id: "run-nested-1".to_string(),
            action: "interrupt".to_string(),
            message: None,
        };
        let (ok, message) = executor
            .resolve_nested_control_request(&interrupt_request)
            .await;
        assert!(ok, "the first interrupt on a live token must succeed");
        assert_eq!(message, "Interrupt requested for nested run run-nested-1.");
        assert!(
            token.is_cancelled(),
            "the run's real interrupt token must now be cancelled"
        );

        // A second interrupt on the now-already-cancelled token has nothing left to interrupt.
        let (ok, message) = executor
            .resolve_nested_control_request(&interrupt_request)
            .await;
        assert!(!ok);
        assert_eq!(
            message,
            "Nested run run-nested-1 has no active child step to interrupt."
        );
    }

    /// T6 parity regression: `action="resume"` with a blank/whitespace-only message must report
    /// pi's exact "Nested resume requires message." notice (`fanout-child.ts:84-85`) BEFORE ever
    /// consulting `currentAgent`/attempting intercom delivery.
    #[tokio::test]
    async fn resolve_nested_control_request_resume_requires_a_non_blank_message() {
        let executor = SubagentExecutor::new();
        {
            let mut controls = executor
                .foreground_controls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            controls.insert(
                "run-nested-2".to_string(),
                ForegroundControlEntry {
                    detach: None,
                    interrupt: CancelToken::new(),
                    current_agent: Some("reviewer".to_string()),
                    current_index: Some(0),
                    current_activity_state: None,
                    mode: crate::background::RunMode::Single,
                    description: None,
                    current_tool: None,
                    current_path: None,
                    turn_count: None,
                    tool_count: None,
                    tokens: None,
                    started_at: crate::time::now_epoch_millis(),
                    updated_at: crate::time::now_epoch_millis(),
                    session_id: None,
                    parent_workflow_run_id: None,
                    workflow_key: None,
                    cwd: None,
                    session_name: None,
                    active_children: std::collections::BTreeMap::new(),
                },
            );
        }
        let blank_message_request = crate::spawn::nested_events::NestedControlRequestRecord {
            event_type: "subagent.nested.control-request".to_string(),
            ts: 0,
            root_run_id: "root".to_string(),
            capability_token: "token".to_string(),
            request_id: "req-resume".to_string(),
            target_run_id: "run-nested-2".to_string(),
            action: "resume".to_string(),
            message: Some("   ".to_string()),
        };
        let (ok, message) = executor
            .resolve_nested_control_request(&blank_message_request)
            .await;
        assert!(!ok);
        assert_eq!(message, "Nested resume requires message.");
    }

    // ---------------------------------------------------------------------------------------
    // SUBA-N05: the foreground control-notice pump's ordering + teardown contract.
    // ---------------------------------------------------------------------------------------

    /// Build the `ControlEvent` a `needs_attention` raise produces, with an explicit reason so
    /// distinct reasons yield distinct `controlNotificationKey`s (pi
    /// `shared/subagent-control.ts:142-145` @v0.43.0).
    fn pump_test_event(
        run_id: &RunId,
        index: u32,
        reason: crate::exec::control::ControlEventReason,
    ) -> crate::exec::control::ControlEvent {
        crate::exec::control::build_control_event(
            crate::background::ActivityState::NeedsAttention,
            crate::exec::control::ControlEventInput {
                event_type: Some(crate::registration::ControlEventType::NeedsAttention),
                ts: 1_700_000_000_000,
                run_id: run_id.as_str().to_string(),
                agent: "scout".to_string(),
                index: Some(index),
                reason: Some(reason),
                ..Default::default()
            },
        )
    }

    /// SUBA-N05 — the ORDERING + TEARDOWN contract [`ForegroundControlNotifier`] exists to provide.
    ///
    /// Upstream gets both for free: `onControlEvent` → `emitControlNotification` → the
    /// `SUBAGENT_CONTROL_EVENT` listener → `handleSubagentControlNotice` is one synchronous
    /// call chain on one event-loop thread, so by the time the child's stdout reader resumes, the
    /// event has been fully applied. cyrup's notice state is behind a `tokio::sync::Mutex` and the
    /// sink is sync, so the hand-off has to cross an async boundary — and the previous revision
    /// crossed it with a bare `tokio::spawn` PER EVENT, which is neither ordered nor ordered
    /// against run teardown.
    ///
    /// This test pins the replacement's guarantee directly, with no sleeping and no scheduler luck:
    ///
    /// 1. The notice lock is held while three events are raised, so the hand-off provably CANNOT
    ///    have been applied yet — the raise path is non-blocking, exactly as the drive loop needs.
    /// 2. `flush()` returns only once all three have been applied. Asserted IMMEDIATELY on return,
    ///    with no `sleep` anywhere: all three debounce timers are armed and the live projection
    ///    already reflects the LAST event (`step_index: 2`), which is the FIFO property.
    /// 3. `forget_run` then leaves the run untracked AND aborts every armed timer — pi's own
    ///    teardown pair (`clearPendingForegroundControlNotices(deps.state, runId)` immediately
    ///    followed by `foregroundControls.delete(runId)`, `subagent-executor.ts:3579-3581`) — and a
    ///    generous settle window afterwards cannot resurrect it.
    ///
    /// Step 2's assertion is what a spawn-per-event hand-off cannot satisfy: it has no barrier to
    /// wait on at all, so the checks would run against zero-to-three applied events depending on
    /// the scheduler. Step 3 is the production bug that shape caused — an event still unpolled at
    /// teardown re-inserted its run into `live_runs`, where nothing ever removes it again, and its
    /// pending notice then passed the "is this run still tracked" check it is supposed to fail.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn control_events_are_applied_in_order_and_never_after_the_run_is_torn_down() {
        let delivered: Arc<std::sync::Mutex<Vec<crate::tui::ControlNotice>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = Arc::clone(&delivered);
        let executor = SubagentExecutor::with_control_notice_sink(Arc::new(
            move |notice: crate::tui::ControlNotice, _trigger: bool| {
                captured
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(notice);
            },
        ));
        // Long enough that no timer can fire during this test: every assertion below is about the
        // PUMP, not about delivery.
        executor
            .set_control_notice_debounce(std::time::Duration::from_secs(600))
            .await;

        let run_id = RunId::new();
        let notifier = executor.foreground_control_notifier(
            run_id.clone(),
            "scout".to_string(),
            crate::exec::control::ResolvedControlConfig::default(),
        );
        executor.notice_state().lock().await.observe_run(
            run_id.clone(),
            crate::tui::notices::LiveRunView {
                current_agent: Some("scout".to_string()),
                current_step_index: Some(0),
                needs_attention: false,
            },
        );

        // Three distinct reasons => three distinct `controlNotificationKey`s => three independent
        // debounce timers, so "all three were applied" is observable rather than coalesced away.
        let events = [
            pump_test_event(&run_id, 0, crate::exec::control::ControlEventReason::Idle),
            pump_test_event(
                &run_id,
                1,
                crate::exec::control::ControlEventReason::ToolFailures,
            ),
            pump_test_event(
                &run_id,
                2,
                crate::exec::control::ControlEventReason::SupervisorRequest,
            ),
        ];

        // (1) Raise all three while the notice lock is held: the hand-off must not block the drive
        // loop, and must not have been applied by the time the last `emit` returns.
        {
            let guard = executor.notice_state().lock().await;
            for event in &events {
                notifier.sink().emit(event);
            }
            assert_eq!(
                guard.live_view(&run_id).and_then(|v| v.current_step_index),
                Some(0),
                "raising an event must not have applied it yet — the lock is still held here"
            );
        }

        // (2) The barrier. No sleep: everything below is asserted on flush's own guarantee.
        notifier.flush().await;
        {
            let guard = executor.notice_state().lock().await;
            assert_eq!(
                guard.live_view(&run_id).and_then(|v| v.current_step_index),
                Some(2),
                "the live projection must reflect the LAST raised event — FIFO, not whichever \
                 hand-off happened to be scheduled last"
            );
            for event in &events {
                let key = crate::tui::ControlNoticeKey {
                    run_id: run_id.clone(),
                    kind: crate::tui::ControlNoticeKind::NeedsAttention,
                    notification_key: crate::exec::control::control_notification_key(event, None),
                };
                assert!(
                    guard.has_pending(&key),
                    "every raised event must have armed its own debounce timer by the time \
                     flush() returns; missing {}",
                    key.notification_key
                );
            }
        }

        // (3) pi's teardown pair, then a settle window a straggler could have used.
        executor.notice_state().lock().await.forget_run(&run_id);
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        {
            let guard = executor.notice_state().lock().await;
            assert!(
                guard.live_view(&run_id).is_none(),
                "a finished run must stay untracked — nothing may re-register it after teardown"
            );
            for event in &events {
                let key = crate::tui::ControlNoticeKey {
                    run_id: run_id.clone(),
                    kind: crate::tui::ControlNoticeKind::NeedsAttention,
                    notification_key: crate::exec::control::control_notification_key(event, None),
                };
                assert!(
                    !guard.has_pending(&key),
                    "forget_run must abort this run's armed timers (pi \
                     clearPendingForegroundControlNotices)"
                );
            }
        }
        assert!(
            delivered
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "with a 600s debounce nothing may have been delivered"
        );
    }

    /// SUBA-N05 — the `notifyChannels` gate, which had ZERO runtime consumers before this change.
    ///
    /// pi routes a raised event onto the transcript channel only when
    /// `controlConfig.notifyChannels.includes("event")` (`subagent-executor.ts:817` @v0.43.0). A
    /// config of `notifyChannels: ["intercom"]` must therefore raise the event (it still lands on
    /// `SingleResult::control_events`) and deliver NO transcript notice. Before this change the
    /// notifier had no channel check at all, so such a config still produced a notice.
    ///
    /// Also pins the two gates that were already correct, so a refactor cannot quietly drop them:
    /// `active_long_running` is never surfaced as a transcript notice
    /// (`control-notices.ts:50`), and an `["event"]` config does surface `needs_attention`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn notify_channels_gates_the_transcript_notice_without_suppressing_the_event() {
        use crate::registration::ControlNotificationChannel;

        for (channels, expect_pending) in [
            (vec![ControlNotificationChannel::Event], true),
            (vec![ControlNotificationChannel::Intercom], false),
            (vec![ControlNotificationChannel::Async], false),
            (Vec::new(), false),
        ] {
            let executor = SubagentExecutor::new();
            executor
                .set_control_notice_debounce(std::time::Duration::from_secs(600))
                .await;
            let run_id = RunId::new();
            let notifier = executor.foreground_control_notifier(
                run_id.clone(),
                "scout".to_string(),
                crate::exec::control::ResolvedControlConfig {
                    notify_channels: channels.clone(),
                    ..crate::exec::control::ResolvedControlConfig::default()
                },
            );
            let event = pump_test_event(&run_id, 0, crate::exec::control::ControlEventReason::Idle);
            notifier.sink().emit(&event);
            notifier.flush().await;

            let key = crate::tui::ControlNoticeKey {
                run_id: run_id.clone(),
                kind: crate::tui::ControlNoticeKind::NeedsAttention,
                notification_key: crate::exec::control::control_notification_key(&event, None),
            };
            assert_eq!(
                executor.notice_state().lock().await.has_pending(&key),
                expect_pending,
                "notifyChannels {channels:?} must {} a transcript notice",
                if expect_pending { "arm" } else { "suppress" }
            );
        }

        // `active_long_running` is telemetry only — never a transcript notice, on any channel set.
        let executor = SubagentExecutor::new();
        executor
            .set_control_notice_debounce(std::time::Duration::from_secs(600))
            .await;
        let run_id = RunId::new();
        let notifier = executor.foreground_control_notifier(
            run_id.clone(),
            "scout".to_string(),
            crate::exec::control::ResolvedControlConfig::default(),
        );
        let long_running = crate::exec::control::build_control_event(
            crate::background::ActivityState::ActiveLongRunning,
            crate::exec::control::ControlEventInput {
                event_type: Some(crate::registration::ControlEventType::ActiveLongRunning),
                ts: 1_700_000_000_000,
                run_id: run_id.as_str().to_string(),
                agent: "scout".to_string(),
                index: Some(0),
                reason: Some(crate::exec::control::ControlEventReason::ActiveLongRunning),
                ..Default::default()
            },
        );
        notifier.sink().emit(&long_running);
        notifier.flush().await;
        let key = crate::tui::ControlNoticeKey {
            run_id: run_id.clone(),
            kind: crate::tui::ControlNoticeKind::NeedsAttention,
            notification_key: crate::exec::control::control_notification_key(&long_running, None),
        };
        assert!(
            !executor.notice_state().lock().await.has_pending(&key),
            "handleSubagentControlNotice drops active_long_running before any debounce is armed"
        );
    }

    /// The turn-end GOAL scan (pi `extension/index.ts:585-601`), driven through the REAL
    /// `HostEvent::AgentEnd` hook: an idle goal mission owned by this session raises exactly one
    /// control notice per turn, delivered immediately and WITHOUT triggering a turn.
    #[tokio::test]
    async fn agent_end_raises_a_goal_continuation_notice_through_the_control_notice_pipeline() {
        use crate::tui::notices::ControlNoticeSink;

        #[derive(Default)]
        struct Recording {
            delivered: std::sync::Mutex<Vec<(crate::tui::ControlNotice, bool)>>,
        }
        impl ControlNoticeSink for Recording {
            fn emit_control_notice(&self, notice: crate::tui::ControlNotice, trigger_turn: bool) {
                self.delivered
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((notice, trigger_turn));
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let sink = Arc::new(Recording::default());
        let executor = Arc::new(SubagentExecutor::with_control_notice_sink(sink.clone()));
        arm_scoped_missions(&executor, dir.path()).await;
        let services: Arc<dyn cyrup_ext::host::HostServices> = Arc::new(FixedSessionIdHost {
            id: Some("goal-session".to_string()),
            file: None,
        });
        executor.set_host_services(services);

        let location = crate::missions::resolve_mission_store_location(
            dir.path(),
            Some(&scoped_missions(dir.path())),
            None,
        );
        let record = crate::missions::create_mission(
            &location,
            &crate::missions::MissionCreateInput {
                title: "Keep going".to_string(),
                objective: "finish the long thing".to_string(),
                goal: Some(true),
                budget: Some(crate::missions::MissionTokenBudget { tokens: 5_000 }),
                status: Some(crate::missions::MissionStatus::Active),
                labels: None,
                owner_session_id: Some("goal-session".to_string()),
            },
            0,
            None,
        )
        .expect("create goal mission");

        assert_eq!(
            executor.raise_goal_continuation_notices(dir.path()).await,
            1
        );
        let delivered = sink
            .delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            delivered.len(),
            1,
            "exactly one notice per idle goal mission per turn"
        );
        let (notice, trigger_turn) = &delivered[0];
        assert!(
            !trigger_turn,
            "a goal notice must NOT trigger a turn (pi source === \"async\")"
        );
        assert_eq!(notice.source, crate::tui::RunSource::Goal);
        assert_eq!(notice.agent.as_deref(), Some("goal mission"));
        assert_eq!(
            notice.key.run_id.as_str(),
            format!("goal-{}-turn-1", record.id)
        );
        assert!(
            notice
                .message
                .contains("Goal mission needs attention: Keep going"),
            "{}",
            notice.message
        );
        assert!(
            notice
                .message
                .contains("Remaining budget: 5000 tokens (0/5000 used)"),
            "{}",
            notice.message
        );
        assert!(
            notice
                .message
                .contains("Next ready action: Continue objective: finish the long thing"),
            "{}",
            notice.message
        );

        // A SECOND turn raises a second, non-deduplicated notice (the run id carries the turn).
        assert_eq!(
            executor.raise_goal_continuation_notices(dir.path()).await,
            1
        );
        let delivered = sink
            .delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            delivered.len(),
            2,
            "the per-turn run id must defeat the at-most-once dedup"
        );
        assert_eq!(
            delivered[1].0.key.run_id.as_str(),
            format!("goal-{}-turn-2", record.id)
        );
    }

    /// G77 — a live FOREGROUND run gets its own refusal pointing at `interrupt`
    /// (`subagent-executor.ts:4797`), not the async not-found text.
    #[tokio::test]
    async fn stopping_a_live_foreground_run_points_at_interrupt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let executor = Arc::new(SubagentExecutor::new());
        {
            let mut controls = executor
                .foreground_controls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            controls.insert(
                "fgstop0001".to_string(),
                ForegroundControlEntry {
                    detach: None,
                    interrupt: CancelToken::new(),
                    current_agent: Some("scout".to_string()),
                    current_index: Some(0),
                    current_activity_state: None,
                    mode: crate::background::RunMode::Single,
                    description: None,
                    current_tool: None,
                    current_path: None,
                    turn_count: None,
                    tool_count: None,
                    tokens: None,
                    started_at: crate::time::now_epoch_millis(),
                    updated_at: crate::time::now_epoch_millis(),
                    session_id: None,
                    parent_workflow_run_id: None,
                    workflow_key: None,
                    cwd: None,
                    session_name: None,
                    active_children: std::collections::BTreeMap::new(),
                },
            );
        }
        let err = executor
            .control_stop(dir.path(), Some("fgstop0001"), None, None)
            .await
            .expect_err("a foreground run is not stoppable");
        assert_eq!(
            err,
            "action='stop' supports async runs only. Use action='interrupt' for foreground runs."
        );
    }
}

/// `children.list`'s second consumer — pi `extension/index.ts:840-841` @v0.68.0, where the
/// turn-end goal scan is handed `listRetainedChildren(DIRS.async, ownerSessionId)`.
#[cfg(test)]
mod retained_children_goal_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;
    #[cfg(unix)]
    use crate::extension::testsupport::write_completing_child_binary;
    use crate::extension::testsupport::{
        FixedSessionIdHost, arm_scoped_missions, dispatch_tool, scoped_missions,
    };
    use crate::extension::tool::SubagentTool;

    /// THE REACHABILITY PROOF for `raise_goal_continuation_notices` passing the REAL retained
    /// list: a goal mission owned by this session whose latest linked run is a settled WORKFLOW
    /// gets its notice wrapped as `Resume retained child <child> (<agent>) for: …`
    /// (`goal_driver.rs::next_ready_action`, reachable only with a non-empty list whose
    /// `parent_run_id` matches). The child is a real workflow child settled through the real
    /// dispatch and read back off the workflow's `status.json`.
    ///
    /// Gutted: revert the call to `&[]` → the message lacks the `Resume retained child` prefix.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_settled_workflow_child_wraps_the_goal_notice_as_a_retained_resume() {
        use crate::tui::notices::ControlNoticeSink;

        #[derive(Default)]
        struct Recording {
            delivered: std::sync::Mutex<Vec<crate::tui::ControlNotice>>,
        }
        impl ControlNoticeSink for Recording {
            fn emit_control_notice(&self, notice: crate::tui::ControlNotice, _trigger_turn: bool) {
                self.delivered
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(notice);
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let script = write_completing_child_binary(dir.path());
        let sink = Arc::new(Recording::default());
        let executor = Arc::new(SubagentExecutor::with_control_notice_sink(sink.clone()));
        arm_scoped_missions(&executor, dir.path()).await;
        executor.set_host_services(Arc::new(FixedSessionIdHost {
            id: Some("session-children".to_string()),
            file: None,
        }));
        {
            let mut cfg = executor.config_cell().lock().await;
            cfg.spawn_command = Some(crate::spawn::SpawnCommand {
                binary: script,
                base_args: Vec::new(),
            });
        }
        let tool = SubagentTool::new(executor.clone(), dir.path().to_path_buf());
        let result = dispatch_tool(
            &tool,
            serde_json::json!({
                "workflow": crate::extension::testsupport::workflow_script_path(
                    "await runs.run(\"a\", { agent: \"worker\", task: \"T\", model: \"sonnet\" });\n\
                     return \"done\";"
                )
            }),
        )
        .await
        .expect("a completing child must not fail the workflow");
        let workflow_run_id = result.details.as_ref().expect("details")["workflowRunId"]
            .as_str()
            .expect("the settlement stamps the run id")
            .to_string();
        let cfg = executor.config_snapshot().await;
        let status: serde_json::Value = serde_json::from_slice(
            &std::fs::read(
                default_async_root_in(&cfg.roots, dir.path())
                    .join(&workflow_run_id)
                    .join("status.json"),
            )
            .expect("the workflow's status.json is on disk"),
        )
        .unwrap();
        let child_run_id = status["steps"][0]["runId"]
            .as_str()
            .expect("the settled row carries the child's run id")
            .to_string();

        // A goal mission owned by the same session, with the WORKFLOW run as its latest link —
        // the shape `mission.attach-run` of a workflow id produces.
        let location = crate::missions::resolve_mission_store_location(
            dir.path(),
            Some(&scoped_missions(dir.path())),
            None,
        );
        let record = crate::missions::create_mission(
            &location,
            &crate::missions::MissionCreateInput {
                title: "Keep going".to_string(),
                objective: "finish the long thing".to_string(),
                goal: Some(true),
                budget: Some(crate::missions::MissionTokenBudget { tokens: 5_000 }),
                status: Some(crate::missions::MissionStatus::Active),
                labels: None,
                owner_session_id: Some("session-children".to_string()),
            },
            0,
            None,
        )
        .expect("create goal mission");
        crate::missions::update_mission(
            &location,
            &record.id,
            &crate::missions::MissionUpdateInput {
                add_runs: vec![crate::missions::MissionRunLink {
                    run_id: workflow_run_id.clone(),
                    mode: crate::missions::MissionRunMode::Workflow,
                    async_dir: None,
                    child_index: None,
                    agent: None,
                    status: Some("complete".to_string()),
                    started_at: None,
                    completed_at: None,
                    usage: None,
                }],
                ..Default::default()
            },
            crate::time::now_epoch_millis(),
            None,
        )
        .expect("attach the workflow run");

        assert_eq!(
            executor.raise_goal_continuation_notices(dir.path()).await,
            1,
            "one idle goal mission, one notice"
        );
        let delivered = sink
            .delivered
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(delivered.len(), 1);
        assert!(
            delivered[0].message.contains(&format!(
                "Next ready action: Resume retained child {child_run_id} (worker) for: Continue \
                 objective: finish the long thing"
            )),
            "the real retained list must reach the goal driver and wrap the action: {}",
            delivered[0].message
        );
    }
}
