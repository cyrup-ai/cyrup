//! What one v2 connection knows about its sessions: which are open, what each is at, and which prompts
//! wait.
//!
//! The rest of the crate says what happens as if the client spoke protocol v1. The desk tells it on in
//! v2, and keeps what v2 adds:
//!
//! - A prompt is answered when its message is in the conversation, with the message's ID. How the work
//!   ends comes later, as the state `idle`.
//! - A prompt that arrives during work waits for its turn, and is taken in when the work ends.
//! - A prompt with a key is taken in once, however often the client sends it.
//! - While a client opens a session, what happens in it waits until the history is out.
//!
//! Everything goes out under one lock, so a client gets it in the order in which it happened.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema as v1;
use agent_client_protocol::v2::{ConnectionTo, Responder, schema as v2};
use agent_client_protocol::{BoxFuture, Client, Error, RequestCancellationHandle};
use cyrup_core::{Content, EntryId};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Notify, watch};

use super::project::{self, Projected, Speaker};
use crate::error::AcpFailure;
use crate::sessions::SessionManager;
use crate::turn::{PromptReply, UserMessages};

/// How long the work of a session may take to stop when the client closes it.
const STOP_TIME: Duration = Duration::from_secs(10);

/// Something that has the same ID in the history as when it happened.
#[derive(PartialEq, Eq, Hash)]
enum Mark {
    User(String),
    Cursor(String),
    Call(String),
}

fn mark(update: &v2::SessionUpdate) -> Option<Mark> {
    match update {
        v2::SessionUpdate::UserMessage(message) => {
            Some(Mark::User(message.message_id.0.to_string()))
        }
        v2::SessionUpdate::CursorUpdate(cursor) => {
            Some(Mark::Cursor(cursor.cursor_id.0.to_string()))
        }
        v2::SessionUpdate::ToolCallUpdate(call) => {
            Some(Mark::Call(call.tool_call_id.0.to_string()))
        }
        _ => None,
    }
}

/// What an update says about a part of something, if it says anything.
fn given<T: Clone>(part: &MaybeUndefined<T>) -> Option<T> {
    match part {
        MaybeUndefined::Value(value) => Some(value.clone()),
        _ => None,
    }
}

/// See the [module docs](self).
pub struct Desk {
    cx: ConnectionTo<Client>,
    manager: Weak<SessionManager>,
    sessions: Mutex<HashMap<v1::SessionId, Session>>,
    /// Some work ended.
    ended: Notify,
    tickets: AtomicU64,
}

/// Where the updates of a session go.
enum Gate {
    /// The client does not know the session yet, or is getting its history: they wait.
    Shut(Vec<v2::SessionUpdate>),
    Open,
    /// The client closed the session.
    Closed,
}

impl Default for Gate {
    fn default() -> Self {
        Self::Shut(Vec::new())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Running,
    RequiresAction,
}

#[derive(Default)]
struct Session {
    gate: Gate,
    /// The client may send prompts.
    is_open: bool,
    is_opening: bool,
    /// The session that this one works for, if it is a subagent's.
    parent: Option<v1::SessionId>,
    work: Option<Work>,
    held: VecDeque<Prompt>,
    /// The message of each prompt that had a key, by the key's hash.
    keys: HashMap<String, v2::MessageId>,
    state: State,
    /// Questions that wait for the person, by number.
    questions: HashMap<u64, RequestCancellationHandle>,
    /// The message that is being written.
    writing: Option<Writing>,
    /// The tool calls that are not done yet.
    calls: Vec<Call>,
    /// The config options as the client has them.
    options: Option<Vec<v2::SessionConfigOption>>,
}

struct Prompt {
    ticket: u64,
    content: Vec<v2::ContentBlock>,
    prompt: Vec<v1::ContentBlock>,
    key: Option<String>,
    /// The request, and each retry of it with the same key.
    replies: Vec<Responder<v2::PromptResponse>>,
    /// Its receivers see when the prompt does not wait any more.
    waits: watch::Sender<()>,
}

struct Work {
    prompt: Prompt,
    is_taken_in: bool,
}

struct Writing {
    speaker: Speaker,
    id: v2::MessageId,
    content: Vec<v2::ContentBlock>,
}

/// A tool call at work, as a client that gets the history again needs it.
struct Call {
    call: v2::ToolCallUpdate,
    terminal: Option<v2::TerminalUpdate>,
    output: Vec<u8>,
}

/// What a client gets when it opens a session.
pub struct Opening {
    pub history: Option<Vec<v2::SessionUpdate>>,
    /// The title, the use of the context and such: what is so now.
    pub now: Vec<v2::SessionUpdate>,
    pub options: Vec<v2::SessionConfigOption>,
    /// The keys of earlier prompts, each with its message.
    pub keys: Vec<(String, EntryId)>,
}

/// The hash of a prompt's key, which the session file can keep. It holds for one session only.
fn hashed(id: &v1::SessionId, key: &v2::IdempotencyKey) -> String {
    let digest = Sha256::new()
        .chain_update(id.0.as_bytes())
        .chain_update([0])
        .chain_update(key.as_str().as_bytes())
        .finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn wire_error(error: Error) -> Option<Box<v2::Error>> {
    project::carry(project::error(error)).map(Box::new)
}

impl Desk {
    pub(crate) fn new(cx: ConnectionTo<Client>, manager: Weak<SessionManager>) -> Arc<Self> {
        Arc::new(Self {
            cx,
            manager,
            sessions: Mutex::default(),
            ended: Notify::new(),
            tickets: AtomicU64::new(0),
        })
    }

    fn sessions(&self) -> MutexGuard<'_, HashMap<v1::SessionId, Session>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, id: &v1::SessionId, session: &mut Session, update: v2::SessionUpdate) {
        match &mut session.gate {
            Gate::Open => self.send_now(id, update),
            Gate::Shut(waiting) => waiting.push(update),
            Gate::Closed => {}
        }
    }

    fn send_now(&self, id: &v1::SessionId, update: v2::SessionUpdate) {
        let id = v2::SessionId::new(id.0.clone());
        // It fails only when the client is gone, and then `serve` ends too.
        let _ = self
            .cx
            .send_notification(v2::UpdateSessionNotification::new(id, update));
    }

    fn set_state(&self, id: &v1::SessionId, session: &mut Session, state: State) {
        if session.state == state {
            return;
        }
        session.state = state;
        self.send(id, session, v2::SessionUpdate::StateUpdate(now(state)));
    }

    // ---- updates --------------------------------------------------------------------------------

    /// Tell the client what happened in a session.
    pub fn show(&self, id: &v1::SessionId, update: v1::SessionUpdate) {
        if let v1::SessionUpdate::SubagentUpdate(update) = update {
            self.show_subagent(id, update);
            return;
        }
        let mut sessions = self.sessions();
        let session = sessions.entry(id.clone()).or_default();
        match project::update(update) {
            // What a subagent is asked comes from its parent, and not from the person.
            Projected::Piece {
                kind: Speaker::User,
                content,
                ..
            } if session.parent.is_some() => {
                let parent = session.parent.clone();
                let mut message =
                    v2::SessionMessage::new(project::new_message_id()).content(vec![*content]);
                if let Some(parent) = parent {
                    message = message.sender_session_id(v2::SessionId::new(parent.0));
                }
                self.send(id, session, v2::SessionUpdate::SessionMessage(message));
            }
            Projected::Piece {
                kind,
                id: of,
                content,
            } => {
                let chunk = session.write(kind, of, *content);
                self.send(id, session, chunk);
            }
            Projected::Updates(updates) => {
                for update in updates {
                    session.writing = None;
                    if session.note(&update) {
                        self.send(id, session, update);
                    }
                }
            }
        }
    }

    /// A subagent's state goes to its own session, and its parent's client sees it there too.
    fn show_subagent(&self, parent: &v1::SessionId, update: v1::SubagentUpdate) {
        let child = update.session_id.clone();
        let Some(update) = project::carry::<v2::SubagentUpdate>(update) else {
            return;
        };
        let state = given(&update.state);
        let mut sessions = self.sessions();
        let is_idle = matches!(state, Some(v2::StateUpdate::Idle(_)));
        if is_idle {
            // The end of the work comes before the word that it ended.
            if let Some(session) = sessions.get_mut(&child) {
                self.end_calls(&child, session);
                session.state = State::Idle;
                if let Some(state) = state.clone() {
                    self.send(&child, session, v2::SessionUpdate::StateUpdate(state));
                }
            }
        }
        let session = sessions.entry(parent.clone()).or_default();
        session.writing = None;
        self.send(parent, session, v2::SessionUpdate::SubagentUpdate(update));
        if is_idle {
            return;
        }
        let waits = matches!(session.gate, Gate::Shut(_));
        let session = sessions.entry(child.clone()).or_default();
        session.parent = Some(parent.clone());
        if !waits {
            session.gate = Gate::Open;
        }
        if let Some(state) = state {
            session.state = State::Running;
            self.send(&child, session, v2::SessionUpdate::StateUpdate(state));
        }
    }

    /// Work that ended leaves no tool call open.
    fn end_calls(&self, id: &v1::SessionId, session: &mut Session) {
        session.writing = None;
        for call in std::mem::take(&mut session.calls) {
            let update = v2::ToolCallUpdate::new(call.call.tool_call_id)
                .status(v2::ToolCallStatus::Cancelled);
            self.send(id, session, v2::SessionUpdate::ToolCallUpdate(update));
        }
    }

    // ---- prompts --------------------------------------------------------------------------------

    /// `session/prompt`. Called on the dispatch loop, so that prompts wait in the order in which they
    /// came.
    pub fn prompt(
        self: &Arc<Self>,
        request: v2::PromptRequest,
        responder: Responder<v2::PromptResponse>,
        embedded_context: bool,
    ) -> Result<(), Error> {
        let id = v1::SessionId::new(request.session_id.0.clone());
        let mut sessions = self.sessions();
        let is_child = sessions.get(&id).is_some_and(|it| it.parent.is_some());
        if is_child {
            return responder.respond_with_error(not_for_subagents());
        }
        let Some(session) = sessions.get_mut(&id).filter(|session| session.is_open) else {
            return responder.respond_with_error(SessionManager::unknown_session(&id).into());
        };
        let key = request.idempotency_key.as_ref().map(|key| hashed(&id, key));
        if let Some(key) = &key {
            if let Some(message) = session.keys.get(key) {
                return responder.respond(v2::PromptResponse::new(message.clone()));
            }
            let work = session.work.iter_mut().map(|work| &mut work.prompt);
            let mut pending = work.chain(session.held.iter_mut());
            if let Some(prompt) = pending.find(|prompt| prompt.key.as_ref() == Some(key)) {
                let waiting = prompt.waits.subscribe();
                self.watch(&id, prompt.ticket, &responder, waiting)?;
                prompt.replies.push(responder);
                return Ok(());
            }
        }
        let prompt = match project::prompt(&request.prompt, embedded_context) {
            Ok(prompt) => prompt,
            Err(failure) => return responder.respond_with_error(failure.into()),
        };
        let ticket = self.tickets.fetch_add(1, Ordering::Relaxed);
        let (waits, waiting) = watch::channel(());
        self.watch(&id, ticket, &responder, waiting)?;
        session.held.push_back(Prompt {
            ticket,
            content: request.prompt,
            prompt,
            key,
            replies: vec![responder],
            waits,
        });
        self.advance(&id, session);
        Ok(())
    }

    /// Withdraw a prompt that waits when the client cancels its request.
    fn watch(
        self: &Arc<Self>,
        id: &v1::SessionId,
        ticket: u64,
        responder: &Responder<v2::PromptResponse>,
        mut waits: watch::Receiver<()>,
    ) -> Result<(), Error> {
        let cancellation = responder.cancellation();
        let (desk, id) = (Arc::clone(self), id.clone());
        self.cx.spawn(async move {
            tokio::select! {
                () = cancellation.cancelled() => desk.withdraw(&id, ticket),
                _ = waits.changed() => {}
            }
            Ok(())
        })
    }

    fn withdraw(&self, id: &v1::SessionId, ticket: u64) {
        let mut sessions = self.sessions();
        let Some(session) = sessions.get_mut(id) else {
            return;
        };
        let at = session
            .held
            .iter()
            .position(|prompt| prompt.ticket == ticket);
        if let Some(prompt) = at.and_then(|at| session.held.remove(at)) {
            prompt.refuse(&Error::request_cancelled());
        }
    }

    /// Start the next prompt that waits, if nothing is at work.
    fn advance(self: &Arc<Self>, id: &v1::SessionId, session: &mut Session) {
        if session.work.is_some() {
            return;
        }
        let Some(manager) = self.manager.upgrade() else {
            return;
        };
        let Some(prompt) = session.held.pop_front() else {
            return;
        };
        let request = v1::PromptRequest::new(id.clone(), prompt.prompt.clone());
        let ticket = Ticket {
            desk: Arc::clone(self),
            id: id.clone(),
            is_answered: false,
        };
        session.work = Some(Work {
            prompt,
            is_taken_in: false,
        });
        tokio::spawn(manager.serve_second(request, ticket));
    }

    /// The prompt at work is a message of the conversation now.
    fn take_in(&self, id: &v1::SessionId, session: &mut Session, message: v2::MessageId) {
        let Some(work) = session.work.as_mut().filter(|work| !work.is_taken_in) else {
            return;
        };
        work.is_taken_in = true;
        let content = std::mem::take(&mut work.prompt.content);
        let replies = std::mem::take(&mut work.prompt.replies);
        if let Some(key) = work.prompt.key.clone() {
            session.keys.insert(key, message.clone());
        }
        if session.state == State::Idle {
            self.set_state(id, session, State::Running);
        }
        session.writing = None;
        self.send(id, session, Speaker::User.whole(message.clone(), content));
        for reply in replies {
            let _ = reply.respond(v2::PromptResponse::new(message.clone()));
        }
    }

    fn end(self: &Arc<Self>, id: &v1::SessionId, result: Result<v1::PromptResponse, Error>) {
        let mut sessions = self.sessions();
        let Some(session) = sessions.get_mut(id) else {
            return;
        };
        let was_cancelled =
            matches!(&result, Ok(done) if done.stop_reason == v1::StopReason::Cancelled);
        let is_taken_in = session.work.as_ref().is_some_and(|work| work.is_taken_in);
        if !is_taken_in && !was_cancelled && result.is_ok() {
            // It was done here, and is no message of the session file.
            self.take_in(id, session, project::new_message_id());
        }
        self.end_calls(id, session);
        let Some(work) = session.work.take() else {
            return;
        };
        if !work.is_taken_in {
            let error = match &result {
                Err(error) => project::error(error.clone()),
                Ok(_) => Error::request_cancelled(),
            };
            work.prompt.refuse(&error);
        }
        if session.state != State::Idle {
            let reason = match result {
                Ok(done) => match done.stop_reason {
                    v1::StopReason::EndTurn => v2::StopReason::EndTurn,
                    v1::StopReason::MaxTokens => v2::StopReason::MaxTokens,
                    v1::StopReason::MaxTurnRequests => v2::StopReason::MaxTurnRequests,
                    v1::StopReason::Refusal => v2::StopReason::Refusal,
                    _ => v2::StopReason::Cancelled,
                },
                Err(error) => {
                    let mut reason = v2::ErrorStopReason::new();
                    reason.error = wire_error(error);
                    v2::StopReason::Error(reason)
                }
            };
            session.state = State::Idle;
            let idle = v2::IdleStateUpdate::new().stop_reason(reason);
            let idle = v2::StateUpdate::Idle(idle);
            self.send(id, session, v2::SessionUpdate::StateUpdate(idle));
        }
        self.ended.notify_waiters();
        self.advance(id, session);
    }

    // ---- the life of a session ------------------------------------------------------------------

    /// Refuse a request that names the session of a subagent, which only its parent can change.
    pub fn is_subagent(&self, id: &v1::SessionId) -> bool {
        self.sessions()
            .get(id)
            .is_some_and(|session| session.parent.is_some())
    }

    /// Whether the client opened this session, and did not close it.
    pub fn is_open(&self, id: &v1::SessionId) -> bool {
        self.sessions().get(id).is_some_and(|it| it.is_open)
    }

    /// Hold back what happens in a session until [`Self::opened`] or [`Self::not_opened`]. `false` when
    /// another request is opening it already.
    pub fn open(&self, id: &v1::SessionId) -> bool {
        let mut sessions = self.sessions();
        let session = sessions.entry(id.clone()).or_default();
        if !matches!(session.gate, Gate::Shut(_)) {
            session.gate = Gate::default();
        }
        !std::mem::replace(&mut session.is_opening, true)
    }

    /// The client has the session: `respond` answers its request, after the history and what is so now.
    /// What happened meanwhile follows the history.
    pub fn opened(&self, id: &v1::SessionId, opening: Opening, respond: impl FnOnce()) {
        let mut sessions = self.sessions();
        let session = sessions.entry(id.clone()).or_default();
        for (key, entry) in opening.keys {
            let message = v2::MessageId::new(entry.as_str());
            session.keys.entry(key).or_insert(message);
        }
        let has_history = opening.history.is_some();
        let mut seen = HashSet::new();
        let mut done = HashSet::new();
        if let Some(history) = opening.history {
            for update in history {
                seen.extend(mark(&update));
                if let v2::SessionUpdate::TerminalUpdate(terminal) = &update
                    && given(&terminal.exit_status).is_some()
                {
                    done.insert(terminal.terminal_id.0.clone());
                }
                self.send_now(id, update);
            }
            for update in session.unfinished() {
                self.send_now(id, update);
            }
            let end = v2::SessionUpdate::ReplayComplete(v2::ReplayComplete::new());
            self.send_now(id, end);
        }
        session.options = Some(opening.options);
        let waiting = std::mem::replace(&mut session.gate, Gate::Open);
        if let Gate::Shut(waiting) = waiting {
            // The history was read while these came in. What is before the last thing that is in it, is
            // in it too. What is being written just went out as a whole.
            let last = waiting
                .iter()
                .rposition(|update| mark(update).is_some_and(|mark| seen.contains(&mark)));
            let writing = session.writing.as_ref().map(|writing| writing.id.clone());
            for (at, update) in waiting.into_iter().enumerate() {
                let is_old = has_history
                    && match &update {
                        v2::SessionUpdate::AgentMessageChunk(chunk)
                        | v2::SessionUpdate::AgentThoughtChunk(chunk) => {
                            last.is_some_and(|last| at < last)
                                || writing.as_ref() == Some(&chunk.message_id)
                        }
                        v2::SessionUpdate::UserMessage(_) | v2::SessionUpdate::CursorUpdate(_) => {
                            last.is_some_and(|last| at <= last)
                        }
                        v2::SessionUpdate::TerminalOutputChunk(chunk) => {
                            done.contains(&chunk.terminal_id.0)
                                || session.is_at_work(&chunk.terminal_id)
                        }
                        _ => false,
                    };
                // The newest state goes out last.
                let is_state = matches!(update, v2::SessionUpdate::StateUpdate(_));
                if !is_old && !is_state && session.is_news(&update) {
                    self.send_now(id, update);
                }
            }
        }
        for update in opening.now {
            self.send_now(id, update);
        }
        self.send_now(id, v2::SessionUpdate::StateUpdate(now(session.state)));
        session.is_open = true;
        session.is_opening = false;
        respond();
        drop(sessions);
        self.open_children(id);
    }

    /// As [`Self::opened`], for a session that the client gets to know with the response.
    pub fn created(
        &self,
        id: &v1::SessionId,
        now_so: Vec<v2::SessionUpdate>,
        options: Vec<v2::SessionConfigOption>,
        respond: impl FnOnce(),
    ) {
        let mut sessions = self.sessions();
        let session = sessions.entry(id.clone()).or_default();
        session.options = Some(options);
        session.is_open = true;
        respond();
        for update in now_so {
            self.send_now(id, update);
        }
        if let Gate::Shut(waiting) = std::mem::replace(&mut session.gate, Gate::Open) {
            for update in waiting {
                if session.is_news(&update) {
                    self.send_now(id, update);
                }
            }
        }
        self.send_now(id, v2::SessionUpdate::StateUpdate(now(session.state)));
    }

    /// Opening failed. A session that was open before stays open, and its client gets what it missed.
    pub fn not_opened(&self, id: &v1::SessionId, respond: impl FnOnce()) {
        let mut sessions = self.sessions();
        respond();
        let Some(session) = sessions.get_mut(id) else {
            return;
        };
        session.is_opening = false;
        if !session.is_open {
            sessions.remove(id);
            return;
        }
        if let Gate::Shut(waiting) = std::mem::replace(&mut session.gate, Gate::Open) {
            for update in waiting {
                self.send_now(id, update);
            }
        }
        drop(sessions);
        self.open_children(id);
    }

    /// The subagents of a session whose client got its history hear again.
    fn open_children(&self, parent: &v1::SessionId) {
        let mut sessions = self.sessions();
        let children = sessions
            .iter_mut()
            .filter(|(_, session)| session.parent.as_ref() == Some(parent));
        for (id, session) in children {
            if let Gate::Shut(waiting) = std::mem::replace(&mut session.gate, Gate::Open) {
                for update in waiting {
                    self.send_now(id, update);
                }
            }
        }
    }

    /// `session/cancel`: the work stops, and the prompts that wait are refused.
    pub fn cancel(&self, id: &v1::SessionId) {
        let mut sessions = self.sessions();
        for (other, session) in sessions.iter_mut() {
            if other == id || session.parent.as_ref() == Some(id) {
                session.withdraw_questions();
            }
        }
        if let Some(session) = sessions.get_mut(id) {
            for prompt in session.held.drain(..) {
                prompt.refuse(&Error::request_cancelled());
            }
        }
        // Under the lock, so that a prompt which comes next is not stopped with these.
        if let Some(manager) = self.manager.upgrade() {
            manager.request_cancel(id);
        }
    }

    /// Stop a session and wait until its work ended. It takes no prompts any more. `true` when the
    /// client had it open.
    pub fn stop(self: &Arc<Self>, id: &v1::SessionId) -> impl Future<Output = bool> + use<> {
        let was_open = match self.sessions().get_mut(id) {
            Some(session) => std::mem::take(&mut session.is_open),
            None => false,
        };
        if was_open {
            self.cancel(id);
        }
        let (desk, id) = (Arc::clone(self), id.clone());
        async move {
            let ended = async {
                loop {
                    let ended = desk.ended.notified();
                    tokio::pin!(ended);
                    ended.as_mut().enable();
                    let is_at_work = desk.sessions().get(&id).is_some_and(|it| it.work.is_some());
                    if !is_at_work {
                        return;
                    }
                    ended.await;
                }
            };
            if tokio::time::timeout(STOP_TIME, ended).await.is_err() {
                tracing::warn!(session_id = %id, "acp: the work of a closed session did not stop");
            }
            was_open
        }
    }

    /// The session is closed: nothing more goes out about it, or about its subagents.
    pub fn closed(&self, id: &v1::SessionId) {
        let mut sessions = self.sessions();
        sessions.retain(|_, session| session.parent.as_ref() != Some(id));
        if let Some(session) = sessions.get_mut(id) {
            let keys = std::mem::take(&mut session.keys);
            *session = Session {
                gate: Gate::Closed,
                keys,
                ..Session::default()
            };
        }
    }

    /// The config options that a request of the client led to. The update about it comes before the
    /// answer, and once.
    pub fn options_changed(&self, id: &v1::SessionId, options: &[v2::SessionConfigOption]) {
        let mut sessions = self.sessions();
        let session = sessions.entry(id.clone()).or_default();
        let update = v2::ConfigOptionUpdate::new(options.to_vec());
        let update = v2::SessionUpdate::ConfigOptionUpdate(update);
        if session.is_news(&update) {
            self.send(id, session, update);
        }
    }

    // ---- questions ------------------------------------------------------------------------------

    /// Ask the client, and say that the session waits for the person meanwhile.
    fn ask<R, T, F>(self: &Arc<Self>, id: v1::SessionId, request: R, read: F) -> Answer<T>
    where
        R: agent_client_protocol::JsonRpcRequest + 'static,
        R::Response: Send + 'static,
        T: Send + 'static,
        F: FnOnce(R::Response) -> Option<T> + Send + 'static,
    {
        let number = self.tickets.fetch_add(1, Ordering::Relaxed);
        let mut sessions = self.sessions();
        let session = sessions.entry(id.clone()).or_default();
        if matches!(session.gate, Gate::Closed) {
            return Box::pin(async { Err(Error::request_cancelled()) });
        }
        let sent = self.cx.send_request(request);
        session.questions.insert(number, sent.cancellation_handle());
        let is_working = session.work.is_some() || session.parent.is_some();
        if is_working && session.state != State::RequiresAction {
            self.change_state(&mut sessions, &id, State::RequiresAction);
        }
        drop(sessions);
        let question = Question {
            desk: Arc::clone(self),
            id,
            number,
        };
        Box::pin(async move {
            let answer = sent.block_task().await;
            drop(question);
            answer.and_then(|answer| read(answer).ok_or_else(Error::internal_error))
        })
    }

    /// [`Self::set_state`], and for a subagent in its parent's session too.
    fn change_state(
        &self,
        sessions: &mut HashMap<v1::SessionId, Session>,
        id: &v1::SessionId,
        state: State,
    ) {
        let Some(session) = sessions.get_mut(id) else {
            return;
        };
        self.set_state(id, session, state);
        let parent = session.parent.clone();
        if let Some(parent) = parent
            && let Some(session) = sessions.get_mut(&parent)
        {
            let update =
                v2::SubagentUpdate::new(v2::SessionId::new(id.0.clone())).state(now(state));
            self.send(&parent, session, v2::SessionUpdate::SubagentUpdate(update));
        }
    }

    pub fn request_permission(
        self: &Arc<Self>,
        request: v1::RequestPermissionRequest,
    ) -> Answer<v1::RequestPermissionResponse> {
        let id = request.session_id.clone();
        match project::permission(request) {
            Some(request) => self.ask(id, request, project::carry),
            None => Box::pin(async { Err(Error::internal_error()) }),
        }
    }

    pub fn create_elicitation(
        self: &Arc<Self>,
        request: v1::CreateElicitationRequest,
    ) -> Answer<v1::CreateElicitationResponse> {
        let id = match &request.mode {
            v1::ElicitationMode::Form(form) => session_of(&form.scope),
            v1::ElicitationMode::Url(url) => session_of(&url.scope),
            _ => None,
        };
        match (id, project::carry::<v2::CreateElicitationRequest>(request)) {
            (Some(id), Some(request)) => self.ask(id, request, project::carry),
            _ => Box::pin(async { Err(Error::internal_error()) }),
        }
    }

    pub fn complete_elicitation(&self, id: &str) {
        let done = v2::CompleteElicitationNotification::new(id.to_string());
        let _ = self.cx.send_notification(done);
    }
}

type Answer<T> = BoxFuture<'static, Result<T, Error>>;

fn session_of(scope: &v1::ElicitationScope) -> Option<v1::SessionId> {
    match scope {
        v1::ElicitationScope::Session(scope) => Some(scope.session_id.clone()),
        _ => None,
    }
}

pub fn not_for_subagents() -> Error {
    let message = "This session is a subagent's, and only its parent can change it".to_owned();
    AcpFailure::InvalidParams { message }.into()
}

fn now(state: State) -> v2::StateUpdate {
    match state {
        State::Idle => v2::StateUpdate::Idle(v2::IdleStateUpdate::new()),
        State::Running => v2::StateUpdate::Running(v2::RunningStateUpdate::new()),
        State::RequiresAction => {
            v2::StateUpdate::RequiresAction(v2::RequiresActionStateUpdate::new())
        }
    }
}

impl Prompt {
    fn refuse(self, error: &Error) {
        for reply in self.replies {
            let _ = reply.respond_with_error(error.clone());
        }
    }
}

impl Session {
    /// The next piece of a message. Pieces of one message go together until something else happens.
    fn write(
        &mut self,
        speaker: Speaker,
        id: Option<v2::MessageId>,
        content: v2::ContentBlock,
    ) -> v2::SessionUpdate {
        let goes_on = self.writing.as_ref().is_some_and(|writing| {
            writing.speaker == speaker && id.as_ref().is_none_or(|id| *id == writing.id)
        });
        if !goes_on {
            self.writing = Some(Writing {
                speaker,
                id: id.unwrap_or_else(project::new_message_id),
                content: Vec::new(),
            });
        }
        let Some(writing) = &mut self.writing else {
            return speaker.chunk(project::new_message_id(), content);
        };
        match (writing.content.last_mut(), &content) {
            (Some(v2::ContentBlock::Text(before)), v2::ContentBlock::Text(more)) => {
                before.text.push_str(&more.text);
            }
            _ => writing.content.push(content.clone()),
        }
        speaker.chunk(writing.id.clone(), content)
    }

    /// Remember what an update says about the tool calls at work, and whether it is news.
    fn note(&mut self, update: &v2::SessionUpdate) -> bool {
        match update {
            v2::SessionUpdate::ToolCallUpdate(update) => return self.note_call(update),
            v2::SessionUpdate::TerminalUpdate(update) => {
                let id = &update.terminal_id.0;
                match self
                    .calls
                    .iter_mut()
                    .find(|it| it.call.tool_call_id.0 == *id)
                {
                    Some(call) => {
                        if let Some(exit) = given(&update.exit_status)
                            && let Some(terminal) = &mut call.terminal
                        {
                            *terminal = terminal.clone().exit_status(exit);
                        }
                    }
                    // The terminal of a call is told of first, and has the call's ID.
                    None => self.calls.push(Call {
                        call: v2::ToolCallUpdate::new(v2::ToolCallId::new(id.clone())),
                        terminal: Some(update.clone()),
                        output: Vec::new(),
                    }),
                }
            }
            v2::SessionUpdate::TerminalOutputChunk(chunk) => {
                use base64::Engine as _;
                let id = &chunk.terminal_id.0;
                let call = self
                    .calls
                    .iter_mut()
                    .find(|it| it.call.tool_call_id.0 == *id);
                let data = base64::engine::general_purpose::STANDARD.decode(&chunk.data);
                if let (Some(call), Ok(data)) = (call, data) {
                    call.output.extend(data);
                }
            }
            _ => return self.is_news(update),
        }
        true
    }

    fn note_call(&mut self, update: &v2::ToolCallUpdate) -> bool {
        let at = self
            .calls
            .iter()
            .position(|it| it.call.tool_call_id == update.tool_call_id);
        let is_done = matches!(
            given(&update.status),
            Some(
                v2::ToolCallStatus::Completed
                    | v2::ToolCallStatus::Failed
                    | v2::ToolCallStatus::Cancelled
            )
        );
        match at.and_then(|at| self.calls.get_mut(at).map(|call| (at, call))) {
            Some((at, _)) if is_done => drop(self.calls.remove(at)),
            Some((_, call)) => {
                let before = call.call.clone();
                merge(&mut call.call, update);
                return call.call != before;
            }
            None if is_done => {}
            None => self.calls.push(Call {
                call: update.clone(),
                terminal: None,
                output: Vec::new(),
            }),
        }
        true
    }

    /// Whether the client does not know this yet. Config options come from more than one place.
    fn is_news(&mut self, update: &v2::SessionUpdate) -> bool {
        let v2::SessionUpdate::ConfigOptionUpdate(update) = update else {
            return true;
        };
        let options = Some(update.config_options.clone());
        let is_news = self.options != options;
        self.options = options;
        is_news
    }

    fn is_at_work(&self, terminal: &v2::TerminalId) -> bool {
        self.calls
            .iter()
            .any(|it| it.call.tool_call_id.0 == terminal.0)
    }

    /// What is under way and in no history: the message that is being written, and the calls at work.
    fn unfinished(&self) -> Vec<v2::SessionUpdate> {
        use base64::Engine as _;
        let mut out = Vec::new();
        for call in &self.calls {
            if let Some(terminal) = call.terminal.clone() {
                let data = base64::engine::general_purpose::STANDARD.encode(&call.output);
                out.push(v2::SessionUpdate::TerminalUpdate(
                    terminal.output(v2::TerminalOutput::new(data)),
                ));
            }
            out.push(v2::SessionUpdate::ToolCallUpdate(call.call.clone()));
        }
        if let Some(writing) = &self.writing {
            let whole = writing.content.clone();
            out.push(writing.speaker.whole(writing.id.clone(), whole));
        }
        out
    }

    fn withdraw_questions(&mut self) {
        for question in self.questions.values() {
            let _ = question.cancel();
        }
    }
}

/// Apply an update to a call, as the client does.
fn merge(call: &mut v2::ToolCallUpdate, update: &v2::ToolCallUpdate) {
    macro_rules! apply {
        ($($field:ident),*) => {
            $(if !update.$field.is_undefined() {
                call.$field = update.$field.clone();
            })*
        };
    }
    apply!(
        name, title, kind, status, content, locations, raw_input, raw_output
    );
}

/// A question that the client did not answer yet. Without this the client keeps asking: the work that
/// needed the answer can end before.
struct Question {
    desk: Arc<Desk>,
    id: v1::SessionId,
    number: u64,
}

impl Drop for Question {
    fn drop(&mut self) {
        let mut sessions = self.desk.sessions();
        let Some(session) = sessions.get_mut(&self.id) else {
            return;
        };
        if let Some(question) = session.questions.remove(&self.number) {
            // Does nothing after an answer.
            let _ = question.cancel();
        }
        if session.questions.is_empty() && session.state == State::RequiresAction {
            self.desk
                .change_state(&mut sessions, &self.id, State::Running);
        }
    }
}

/// The prompt at work, which the turn holds until it is done.
pub struct Ticket {
    desk: Arc<Desk>,
    id: v1::SessionId,
    is_answered: bool,
}

impl PromptReply for Ticket {
    fn deliver(mut self, result: Result<v1::PromptResponse, Error>) {
        self.is_answered = true;
        self.desk.end(&self.id, result);
    }

    fn is_command(&mut self) {
        let mut sessions = self.desk.sessions();
        if let Some(session) = sessions.get_mut(&self.id) {
            self.desk
                .take_in(&self.id, session, project::new_message_id());
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if !self.is_answered {
            self.desk.end(&self.id, Err(Error::internal_error()));
        }
    }
}

impl UserMessages for Desk {
    fn key(&self, id: &v1::SessionId) -> Option<String> {
        let sessions = self.sessions();
        let work = sessions.get(id)?.work.as_ref()?;
        (!work.is_taken_in)
            .then(|| work.prompt.key.clone())
            .flatten()
    }

    fn taken_in(&self, id: &v1::SessionId, entry: Option<EntryId>, content: &[Content]) {
        let message = match entry {
            Some(entry) => v2::MessageId::new(entry.as_str()),
            None => project::new_message_id(),
        };
        let mut sessions = self.sessions();
        let session = sessions.entry(id.clone()).or_default();
        if session.work.as_ref().is_some_and(|work| !work.is_taken_in) {
            self.take_in(id, session, message);
            return;
        }
        // A message that reached the run on another way, as steering does.
        session.writing = None;
        let blocks = project::blocks(content);
        self.send(id, session, Speaker::User.whole(message, blocks));
    }
}
