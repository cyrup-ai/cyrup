//! The steering / follow-up queues and abort.
//!
//! Pi `agent-session.ts:476-477,1393-1416,1545`. The facade mirrors of the agent's authoritative
//! queues (for `queue_update` emission and introspection), their drain modes, and the two abort
//! entry points — the fire-and-forget `abort` and the bounded `abort_and_settle`.

use cyrup_agent::AgentMessage;

use crate::error::SessionServiceError;
use crate::event::{AgentSessionEvent, StreamingBehavior, UserInput};

use super::AgentSession;

/// Upper bound on the `await this.waitForIdle()` tail of [`AgentSession::abort_and_settle`]
/// (SEAM-024). Pi's `abort()` awaits unboundedly (agent-session.ts:1545), but its callers are a
/// browser-style event loop; here the same await sits on `dispose`, i.e. on every `quit`, every
/// session replacement and the RPC `abort` verb, so a tool wedged in an uninterruptible syscall
/// would otherwise make the process unkillable-by-Ctrl-C. On expiry the caller continues exactly as
/// the pre-SEAM-024 fire-and-forget `abort()` did — never worse than the old behaviour.
const ABORT_SETTLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// What became of a message for the run that is under way ([`AgentSession::steer_run`]).
#[derive(Debug)]
pub enum Steer {
    /// The run reads it after the tools that it has started.
    Queued(Steered),
    /// An `input` handler of an extension took it.
    Handled,
    /// There is no run.
    Idle,
}

/// A message for a run, for [`AgentSession::take_back`].
#[derive(Clone, Debug)]
pub struct Steered {
    input: UserInput,
    message: Box<AgentMessage>,
}

impl Steered {
    /// The time tells it from the same text that somebody else queued.
    #[must_use]
    pub fn new(input: UserInput) -> Self {
        let mut message = input.clone().into_agent_message();
        if let AgentMessage::User { timestamp, .. } = &mut message {
            *timestamp = Some(super::now_ms());
        }
        let message = Box::new(message);
        Self { input, message }
    }

    /// What was queued.
    #[must_use]
    pub fn input(&self) -> &UserInput {
        &self.input
    }
}

impl AgentSession {
    /// [`Self::steer`] for a caller that has to know that the message was read.
    ///
    /// [CYRUP-DELTA] A run looks for messages a last time before it ends. One that comes after that
    /// waits in the queue for the next run, whenever that is. So the caller keeps the [`Steered`] and
    /// takes it back when the run has settled.
    ///
    /// # Errors
    ///
    /// As [`Self::steer`].
    pub async fn steer_run(&self, input: UserInput) -> Result<Steer, SessionServiceError> {
        if !self.is_run_active() {
            return Ok(Steer::Idle);
        }
        let steer = StreamingBehavior::Steer;
        let Some(input) = self.ready_to_queue(input, steer).await? else {
            return Ok(Steer::Handled);
        };
        let steered = Steered::new(input);
        Self::lock(&self.steering_messages).push(steered.input.text.clone());
        self.agent.steer(AgentMessage::clone(&steered.message));
        self.emit_queue_update().await;
        Ok(Steer::Queued(steered))
    }

    /// Take out of the queue what no run has read, in order. It has been through the `input` handlers
    /// and its templates are expanded.
    pub async fn take_back(&self, steered: Vec<Steered>) -> Vec<UserInput> {
        let mut unread = Vec::new();
        for Steered { input, message } in steered {
            let mut found = false;
            let taken = self.agent.take_steering_where(|queued| {
                let is_first = !found && *queued == *message;
                found |= is_first;
                is_first
            });
            if !taken.is_empty() {
                let mut mirror = Self::lock(&self.steering_messages);
                if let Some(at) = mirror.iter().position(|text| *text == input.text) {
                    mirror.remove(at);
                }
                drop(mirror);
                unread.push(UserInput {
                    expand_templates: false,
                    ..input
                });
            }
        }
        if !unread.is_empty() {
            self.emit_queue_update().await;
        }
        unread
    }

    /// The pending steering messages, in order (Pi `getSteeringMessages`, agent-session.ts:1408).
    pub fn steering_messages(&self) -> Vec<String> {
        Self::lock(&self.steering_messages).clone()
    }

    /// The pending follow-up messages, in order (Pi `getFollowUpMessages`, agent-session.ts:1412).
    pub fn follow_up_messages(&self) -> Vec<String> {
        Self::lock(&self.follow_up_messages).clone()
    }

    /// Total queued (steering + follow-up) message count (Pi `pendingMessageCount`,
    /// agent-session.ts:1393).
    pub fn pending_message_count(&self) -> usize {
        Self::lock(&self.steering_messages).len() + Self::lock(&self.follow_up_messages).len()
    }

    /// Clear both queues (Pi `clearQueue`, agent-session.ts:1416): drains the agent's authoritative
    /// queues and the facade mirrors, then emits `queue_update`.
    pub async fn clear_queue(&self) {
        self.agent.clear_all_queues();
        Self::lock(&self.steering_messages).clear();
        Self::lock(&self.follow_up_messages).clear();
        self.emit_queue_update().await;
    }

    /// Take-all both queues and RETURN what was drained, in Pi's `(steering, followUp)` shape
    /// (`AgentSession.clearQueue()` returns `{steering, followUp}`, agent-session.ts:1416 — the
    /// value `restoreQueuedMessagesToEditor` reads at interactive-mode.ts:4065).
    ///
    /// [`Self::clear_queue`] throws that value away, which forces a caller that wants the text to
    /// read `steering_messages()`/`follow_up_messages()` first and clear second — a lost-update race
    /// with a concurrent `steer`/`follow_up`. This is the atomic form: the mirrors and the agent's
    /// authoritative queues are taken in one pass (`Agent::drain_queues_for_restore`), then
    /// `queue_update` is emitted so the footer count drops to zero.
    pub async fn drain_queue(&self) -> (Vec<String>, Vec<String>) {
        // Both mirrors are taken under their guards together so the pair is consistent; the agent
        // drain happens after they are released, keeping the facade→agent lock nesting `steer` /
        // `follow_up` avoid (they too drop the mirror guard before calling into the agent).
        let drained = {
            let mut steering = Self::lock(&self.steering_messages);
            let mut follow_up = Self::lock(&self.follow_up_messages);
            (
                std::mem::take(&mut *steering),
                std::mem::take(&mut *follow_up),
            )
        };
        // Discarded: the agent's queued copies duplicate the mirror text taken just above.
        let _ = self.agent.drain_queues_for_restore();
        self.emit_queue_update().await;
        drained
    }

    /// Emit a `queue_update` snapshot of both facade queues (Pi `_emitQueueUpdate`,
    /// agent-session.ts:1382).
    pub(super) async fn emit_queue_update(&self) {
        let steering = Self::lock(&self.steering_messages).clone();
        let follow_up = Self::lock(&self.follow_up_messages).clone();
        self.fanout_emit(AgentSessionEvent::QueueUpdate {
            steering,
            follow_up,
        })
        .await;
    }

    /// Interrupt the active run (idempotent, R-11-018 / func-02 R-02-045).
    ///
    /// SEAM-023 — the retry backoff is cancelled FIRST, exactly as Pi's `abort()` does
    /// (`abortRetry(); this.agent.abort(); await this.waitForIdle();`, agent-session.ts:1542-1546).
    /// `agent.abort()` cancels the PER-RUN token; the auto-retry backoff sleeps on a *separate*
    /// child of `session_cancel` ([`Self::prepare_retry`]), so without this an Escape / SIGINT /
    /// RPC `abort` landing during provider-retry backoff left the backoff running and the retry
    /// fired later against a session the user had already aborted.
    ///
    /// This is the SYNCHRONOUS half (what a signal handler and `ctx.abort()` need). Callers that
    /// must observe the run actually settle — teardown, compaction, the RPC `abort` verb — use
    /// [`Self::abort_and_settle`], which adds Pi's `await this.waitForIdle()` tail.
    pub fn abort(&self) {
        // Pi `abort()` (`agent-session.ts:2075-2085` @v0.87.1), in this exact order:
        //   if (this._isAgentRunActive) this._agentRunAbortRequested = true;
        //   this.abortRetry(); this.abortCompaction(); this.abortBranchSummary();
        //   if (this._isBeforeSettle) this._abortDuringBeforeSettle = true;
        //   this.agent.abort(); await this.waitForIdle();
        //
        // SESS-062: cyrup reached only `abortRetry()` + `agent.abort()`. The compaction and
        // branch-summary cancels were live but unreachable from here (only the TUI Escape path
        // called them), and there was NO run-abort latch at all — so an abort landing after
        // `agent_end` was a no-op (`agent.abort()` cancels a token no run holds) and
        // `handle_post_agent_run` went on to retry / compact / continue regardless.
        if self.is_run_active() {
            self.set_abort_requested(true);
        }
        self.abort_retry();
        self.abort_compaction();
        self.abort_branch_summary();
        // EXT-078: an abort while the `agent_before_settle` chain runs stops the continuation it
        // could ask for (`if (this._isBeforeSettle) this._abortDuringBeforeSettle = true;`,
        // `agent-session.ts:2441` @v1.1.0).
        if self
            .is_before_settle
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.abort_during_before_settle
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        self.agent.abort();
    }

    /// Interrupt the active run **and await its settlement** — the full Pi `abort()`
    /// (agent-session.ts:1542-1546: `this.abortRetry(); this.agent.abort(); await
    /// this.waitForIdle();`), in that exact order.
    ///
    /// SEAM-024. The order is load-bearing and the reason this is not simply
    /// `wait_for_idle().await` after a plain abort: the retry backoff sleeps on a child of
    /// `session_cancel` that `agent.abort()` does not touch, so awaiting idle BEFORE cancelling it
    /// would block for the whole remaining backoff (up to `retry.maxAgentDelayMs`).
    ///
    /// Pi's `teardownCurrent` states why teardown must await: "Settle any active response first so
    /// the aborted turn (including tool results) is persisted to the outgoing session before it is
    /// replaced" (agent-session-runtime.ts:167-169), and its RPC `abort` verb likewise replies only
    /// after `await session.abort()` (rpc-mode.ts:427-430).
    ///
    /// Unlike Pi the wait is BOUNDED ([`ABORT_SETTLE_TIMEOUT`]): a wedged tool must not make `quit`
    /// hang forever. On expiry the caller proceeds exactly as the old fire-and-forget `abort()` did.
    pub async fn abort_and_settle(&self) {
        self.abort();
        let _ = tokio::time::timeout(ABORT_SETTLE_TIMEOUT, self.wait_for_run_settled()).await;
    }

    /// The agent's current steering mode (Pi `steeringMode` getter, agent-session.ts:845).
    pub fn steering_mode(&self) -> cyrup_agent::QueueMode {
        *Self::lock(&self.steering_mode)
    }

    /// The agent's current follow-up mode (Pi `followUpMode` getter, agent-session.ts:850).
    pub fn follow_up_mode(&self) -> cyrup_agent::QueueMode {
        *Self::lock(&self.follow_up_mode)
    }

    /// Set the steering-message delivery mode (Pi `setSteeringMode`, agent-session.ts:1631).
    pub fn set_steering_mode(&self, mode: cyrup_agent::QueueMode) {
        self.agent.set_steering_mode(mode);
        *Self::lock(&self.steering_mode) = mode;
    }

    /// Set the follow-up-message delivery mode (Pi `setFollowUpMode`, agent-session.ts:1640).
    pub fn set_follow_up_mode(&self, mode: cyrup_agent::QueueMode) {
        self.agent.set_follow_up_mode(mode);
        *Self::lock(&self.follow_up_mode) = mode;
    }
}
