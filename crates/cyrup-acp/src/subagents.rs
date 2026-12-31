//! Shows each subagent to the client as a session of its own, below the chat that started it.
//!
//! [CYRUP-DELTA] pi-acp has nothing here: a subagent is one tool call to it, with a text that changes.
//! The protocol has a place for them ([subagents]), and a client that asks for it with
//! `clientCapabilities.subagents` gets:
//!
//! - `subagent_update` on the chat: the agent's name, the first line of its task, where it works,
//!   whether it is at work, and that it can be cancelled;
//! - its messages, tool calls and cost under a session id of its own, and that id in the tool call
//!   that started it;
//! - its questions for permission under that id too, with the call that they are about
//!   ([`crate::permission`]).
//!
//! `session/cancel` with that id stops it alone. For any other client nothing changes.
//!
//! # Order
//!
//! The events of the chat and those of its subagents arrive on two channels, and the client must hear
//! of a tool call before it hears who it started. [`crate::turn::TurnActor`] therefore reads both: it
//! tells the view which calls it has announced ([`SubagentView::before`], [`SubagentView::after`]),
//! and the view holds back a subagent whose call is not among them.
//!
//! # Limits
//!
//! A subagent in the background goes on after the call that started it, in a process that does not
//! report here, and one that a subagent starts is a tool call of that subagent. One of a `/` command
//! such as `/run` has no tool call to belong to. A subagent's own diff
//! is the text that its tool returns, because its files cannot be read at the right moment from here.
//! After `session/load` a chat's cost starts without that of its earlier subagents.
//!
//! [subagents]: https://agentclientprotocol.com/protocol/v1/subagents

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, Cost, Error, ErrorStopReason, IdleStateUpdate, IdleStopReason,
    RunningStateUpdate, SessionCancelCapabilities, SessionId, SessionReference, SessionUpdate,
    StateUpdate, SubagentSessionCapabilities, SubagentUpdate, ToolCallContent, ToolCallId,
    ToolCallUpdate, ToolCallUpdateFields, UsageUpdate,
};
use cyrup_core::CancelToken;
use cyrup_session_svc::{
    AgentSessionEvent, ChildAgent, ChildAgentEnd, ChildAgentEvent, ChildAgentSink,
};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::ids::AbsCwd;
use crate::ledger::ToolCallLedger;
use crate::translate::translate;

/// How much of a task's first line describes a subagent.
const DESCRIPTION_CHARS: usize = 200;

/// The subagents of one chat, for everything that needs to find one: `session/cancel`, a question
/// for permission, and the chat's cost.
#[derive(Clone, Default)]
pub struct Subagents(Arc<Mutex<Known>>);

#[derive(Default)]
struct Known {
    /// The ones at work, by the id that the client has.
    running: HashMap<SessionId, Running>,
    /// What all of them cost until now, in dollars.
    cost: f64,
}

struct Running {
    stop: CancelToken,
    cwd: PathBuf,
    /// The id that its own process gives its session.
    session: Option<String>,
}

impl Subagents {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Stop the subagent that the client knows by `id`. `false` when there is none at work.
    pub fn stop(&self, id: &SessionId) -> bool {
        let known = self.known();
        let running = known.running.get(id);
        if let Some(running) = running {
            running.stop.cancel();
        }
        running.is_some()
    }

    /// The client's id of the subagent whose own session is `session`, and where it works.
    #[must_use]
    pub fn find(&self, session: &str) -> Option<(SessionId, PathBuf)> {
        let known = self.known();
        let mut running = known.running.iter();
        let (id, it) = running.find(|(_, it)| it.session.as_deref() == Some(session))?;
        Some((id.clone(), it.cwd.clone()))
    }

    /// Add what they cost to the chat's own cost, as the protocol wants it.
    #[must_use]
    pub fn with_cost(&self, mut usage: UsageUpdate) -> UsageUpdate {
        if let Some(cost) = &mut usage.cost {
            cost.amount += self.known().cost;
        }
        usage
    }

    /// The chat is another one now.
    pub fn reset(&self) {
        *self.known() = Known::default();
    }
}

/// What the client gets, and for which session.
#[derive(Debug)]
pub enum Shown {
    /// For the chat.
    Chat(SessionUpdate),
    /// For a subagent.
    Subagent(SessionId, SessionUpdate),
    /// What a subagent used, which needs the size of the model's context.
    Usage {
        id: SessionId,
        provider: String,
        model: String,
        used: u64,
        cost: f64,
    },
}

/// Turns the events of subagents into updates. Owned by the chat's [`crate::turn::TurnActor`].
pub struct SubagentView {
    events: mpsc::UnboundedReceiver<ChildAgentEvent>,
    known: Subagents,
    /// Where the chat works.
    cwd: AbsCwd,
    terminals: bool,
    running: HashMap<String, Child>,
    /// The tool calls that the client has heard of. A call that a tool made leads to the one that the
    /// client knows.
    calls: HashMap<String, ToolCallId>,
    /// Events of subagents whose tool call it has not.
    held: Vec<ChildAgentEvent>,
    /// The tool calls that started one.
    links: HashMap<ToolCallId, Link>,
}

struct Child {
    id: SessionId,
    ledger: ToolCallLedger,
    cost: f64,
}

#[derive(Default)]
struct Link {
    subagents: Vec<SessionId>,
    /// The call's content without them. Each update of a call replaces all of it.
    content: Vec<ToolCallContent>,
}

impl SubagentView {
    /// The view, and where the session is to send its subagents. `terminals` as for
    /// [`ToolCallLedger::with_terminals`].
    #[must_use]
    pub fn new(known: Subagents, cwd: AbsCwd, terminals: bool) -> (ChildAgentSink, Self) {
        let (sink, events) = mpsc::unbounded_channel();
        let view = Self {
            events,
            known,
            cwd,
            terminals,
            running: HashMap::new(),
            calls: HashMap::new(),
            held: Vec::new(),
            links: HashMap::new(),
        };
        (sink, view)
    }

    /// The next event. Cancel-safe.
    pub async fn next(&mut self) -> Option<ChildAgentEvent> {
        self.events.recv().await
    }

    /// What is to be sent before `event` of the chat: a subagent says that it is done before its tool
    /// does.
    pub fn before(&mut self, event: &AgentSessionEvent, out: &mut Vec<Shown>) {
        while let Ok(event) = self.events.try_recv() {
            self.on_event(event, out);
        }
        match event {
            AgentSessionEvent::AgentSettled { .. } | AgentSessionEvent::SessionReplaced { .. } => {
                // Rather late than never.
                for event in std::mem::take(&mut self.held) {
                    self.show(event, out);
                }
                self.calls.clear();
                self.links.clear();
            }
            _ => {}
        }
    }

    /// What is to be sent after `event` of the chat.
    pub fn after(&mut self, event: &AgentSessionEvent, out: &mut Vec<Shown>) {
        let known = match event {
            AgentSessionEvent::ToolExecutionStart { tool_call_id, .. } => {
                Some((tool_call_id, ToolCallId::new(tool_call_id.as_str())))
            }
            AgentSessionEvent::NestedToolExecutionStart {
                tool_call_id,
                parent_tool_call_id,
                ..
            } => self
                .calls
                .get(parent_tool_call_id.as_str())
                .map(|call| (tool_call_id, call.clone())),
            _ => None,
        };
        let Some((id, call)) = known else { return };
        self.calls.insert(id.to_string(), call);
        for event in std::mem::take(&mut self.held) {
            self.on_event(event, out);
        }
    }

    /// Keep the subagents of a tool call in its content.
    pub fn link(&mut self, update: &mut SessionUpdate) {
        let SessionUpdate::ToolCallUpdate(update) = update else {
            return;
        };
        if let Some(link) = self.links.get_mut(&update.tool_call_id)
            && let Some(content) = &mut update.fields.content
        {
            link.content.clone_from(content);
            content.extend(references(&link.subagents));
        }
    }

    /// Handle an event of a subagent, or hold it back until the client knows its tool call.
    pub fn on_event(&mut self, event: ChildAgentEvent, out: &mut Vec<Shown>) {
        let is_held = match &event {
            ChildAgentEvent::Started(child) => !self.calls.contains_key(&child.tool_call),
            ChildAgentEvent::Line { id, .. } | ChildAgentEvent::Ended { id, .. } => {
                !self.running.contains_key(id)
            }
        };
        if is_held {
            self.held.push(event);
        } else {
            self.show(event, out);
        }
    }

    fn show(&mut self, event: ChildAgentEvent, out: &mut Vec<Shown>) {
        match event {
            ChildAgentEvent::Started(child) => self.begin(child, out),
            ChildAgentEvent::Line { id, line } => {
                if let Some(child) = self.running.get_mut(&id) {
                    child.line(&line, &self.known, out);
                }
            }
            ChildAgentEvent::Ended { id, end } => {
                let Some(child) = self.running.remove(&id) else {
                    return;
                };
                self.known.known().running.remove(&child.id);
                let reason = match end {
                    ChildAgentEnd::Done => IdleStopReason::EndTurn,
                    ChildAgentEnd::Stopped => IdleStopReason::Cancelled,
                    ChildAgentEnd::Failed(reason) => {
                        let error = Error::new(-32603, reason);
                        ErrorStopReason::new().error(error).into()
                    }
                };
                let state = StateUpdate::Idle(IdleStateUpdate::new().stop_reason(reason));
                out.push(Shown::Chat(SessionUpdate::SubagentUpdate(
                    SubagentUpdate::new(child.id).state(state),
                )));
            }
        }
    }

    fn begin(&mut self, child: ChildAgent, out: &mut Vec<Shown>) {
        let id = SessionId::new(child.id.clone());
        let can = SubagentSessionCapabilities::new().cancel(SessionCancelCapabilities::new());
        let mut update = SubagentUpdate::new(id.clone())
            .title(child.agent)
            .description(describe(&child.task))
            .capabilities(can)
            .state(StateUpdate::Running(RunningStateUpdate::new()));
        let cwd = AbsCwd::parse(child.cwd.clone()).ok();
        if cwd.is_some() {
            update = update.cwd(child.cwd.clone());
        }
        out.push(Shown::Chat(SessionUpdate::SubagentUpdate(update)));

        if let Some(call) = self.calls.get(&child.tool_call) {
            let link = self.links.entry(call.clone()).or_default();
            link.subagents.push(id.clone());
            let mut content = link.content.clone();
            content.extend(references(&link.subagents));
            let fields = ToolCallUpdateFields::new().content(content);
            out.push(Shown::Chat(SessionUpdate::ToolCallUpdate(
                ToolCallUpdate::new(call.clone(), fields),
            )));
        }
        let task = ContentChunk::new(ContentBlock::from(child.task));
        out.push(Shown::Subagent(
            id.clone(),
            SessionUpdate::UserMessageChunk(task),
        ));

        self.known.known().running.insert(
            id.clone(),
            Running {
                stop: child.stop,
                cwd: child.cwd,
                session: None,
            },
        );
        let ledger = ToolCallLedger::new(cwd.unwrap_or_else(|| self.cwd.clone()));
        self.running.insert(
            child.id,
            Child {
                id,
                ledger: ledger.with_terminals(self.terminals),
                cost: 0.0,
            },
        );
    }
}

impl Child {
    /// A line of its own `--mode json` output. What this does not read, it leaves out.
    fn line(&mut self, line: &str, known: &Subagents, out: &mut Vec<Shown>) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            return;
        };
        match text(&event, "type") {
            // Again for each attempt, when the first model did not work.
            "session" => {
                if let Some(running) = known.known().running.get_mut(&self.id) {
                    running.session = Some(text(&event, "id").to_string());
                }
            }
            "message_update" => {
                let Some(part) = event.get("assistantMessageEvent") else {
                    return;
                };
                let chunk = || ContentChunk::new(ContentBlock::from(text(part, "delta")));
                let update = match text(part, "type") {
                    "text_delta" => SessionUpdate::AgentMessageChunk(chunk()),
                    "thinking_delta" => SessionUpdate::AgentThoughtChunk(chunk()),
                    _ => return,
                };
                out.push(Shown::Subagent(self.id.clone(), update));
            }
            "message_end" => {
                let Some(message) = event.get("message") else {
                    return;
                };
                if text(message, "role") != "assistant" {
                    return;
                }
                let usage = message.get("usage").cloned().unwrap_or_default();
                let Ok(usage) = serde_json::from_value::<cyrup_core::Usage>(usage) else {
                    return;
                };
                self.cost += usage.cost.total;
                known.known().cost += usage.cost.total;
                out.push(Shown::Usage {
                    id: self.id.clone(),
                    provider: text(message, "provider").to_string(),
                    model: text(message, "model").to_string(),
                    used: usage.total_tokens,
                    cost: self.cost,
                });
            }
            _ => {
                let Some(event) = tool_event(&event) else {
                    return;
                };
                let updates = translate(&mut self.ledger, &event, None).updates;
                let updates = updates.into_iter();
                out.extend(updates.map(|update| Shown::Subagent(self.id.clone(), update)));
            }
        }
    }
}

/// The text of a field, empty when there is none.
fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value.get(field).and_then(Value::as_str).unwrap_or_default()
}

/// The event of a tool call that the model made.
fn tool_event(event: &Value) -> Option<AgentSessionEvent> {
    // One that a tool made, as in `translate`.
    if event.get("parentToolCallId").is_some() {
        return None;
    }
    let tool_call_id = cyrup_core::ToolCallId::from(event.get("toolCallId")?.as_str()?);
    let tool_name = event.get("toolName")?.as_str()?.to_string();
    let field = |name: &str| event.get(name).cloned().unwrap_or_default();
    Some(match text(event, "type") {
        "tool_execution_start" => AgentSessionEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            args: field("args"),
        },
        "tool_execution_update" => AgentSessionEvent::ToolExecutionUpdate {
            tool_call_id,
            tool_name,
            args: field("args"),
            partial_result: field("partialResult"),
        },
        "tool_execution_end" => AgentSessionEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            result: field("result"),
            is_error: event.get("isError") == Some(&Value::Bool(true)),
            duration_ms: event.get("durationMs").and_then(Value::as_u64),
        },
        _ => return None,
    })
}

fn references(ids: &[SessionId]) -> impl Iterator<Item = ToolCallContent> {
    let ids = ids.iter();
    ids.map(|id| SessionReference::new(id.clone()).into())
}

/// The first line of a task that says something.
fn describe(task: &str) -> String {
    let mut lines = task.lines().map(str::trim);
    let line = lines.find(|line| !line.is_empty()).unwrap_or_default();
    match line.char_indices().nth(DESCRIPTION_CHARS) {
        Some((end, _)) => format!("{}…", line.get(..end).unwrap_or_default()),
        None => line.to_string(),
    }
}

/// `usage_update` for a subagent whose model has room for `size` tokens.
pub(crate) fn usage(used: u64, size: u64, cost: f64) -> SessionUpdate {
    SessionUpdate::UsageUpdate(UsageUpdate::new(used, size).cost(Cost::new(cost, "USD")))
}
