//! Protocol v2, for a client that asks for it in `initialize`. Everybody else gets v1, as before.
//!
//! v2 is a draft, and so is this. One session manager serves both versions: [`desk`] keeps what only v2
//! has, and [`project`] says in v2 what the manager says in v1.

mod desk;
mod project;

use std::sync::Arc;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema as v1;
use agent_client_protocol::v2::{ConnectionTo, Responder, schema as v2};
use agent_client_protocol::{Agent, Client, ConnectTo, Error, UntypedMessage};

pub use desk::{Desk, Ticket};
use desk::{Opening, not_for_subagents};

use crate::connection::{AGENT_NAME, AGENT_VERSION, AcpConnection, ClientView, method_not_found};
use crate::error::AcpFailure;
use crate::ids::AcpSessionId;
use crate::sessions::{LoadOutcome, SessionManager};
use crate::status::ClientFeatures;

impl ClientView {
    /// What a v2 client can do. Most of what a v1 client has to ask for is part of v2.
    fn from_second(request: &v2::InitializeRequest) -> Self {
        let can = &request.capabilities;
        let ask = can.elicitation.as_ref();
        Self {
            protocol_version: ProtocolVersion::V2,
            auth_terminal: can
                .auth
                .as_ref()
                .is_some_and(|auth| auth.terminal.is_some()),
            terminal_auth_meta: false,
            terminal: false,
            elicitation: ask.is_some_and(|ask| ask.form.is_some()),
            elicitation_links: ask.is_some_and(|ask| ask.url.is_some()),
            features: ClientFeatures {
                notices: true,
                compaction: true,
                config_options: true,
                terminal_output: true,
                subagents: true,
                cursors: true,
                whole_messages: true,
            },
        }
    }
}

fn embedded_context() -> bool {
    let setting = std::env::var(crate::config_options::EMBEDDED_CONTEXT_ENV).ok();
    crate::config_options::embedded_context_enabled(setting.as_deref())
}

fn capabilities() -> v2::AgentCapabilities {
    let mut prompt = v2::PromptCapabilities::new().image(v2::PromptImageCapabilities::new());
    if embedded_context() {
        prompt = prompt.embedded_context(v2::PromptEmbeddedContextCapabilities::new());
    }
    let mcp = v2::McpCapabilities::new()
        .stdio(v2::McpStdioCapabilities::new())
        .http(v2::McpHttpCapabilities::new());
    let system_prompt = v2::SessionSystemPromptCapabilities::new().mode(
        v2::SessionSystemPromptModeCapabilities::new()
            .override_(v2::SessionSystemPromptOverrideCapabilities::new()),
    );
    v2::AgentCapabilities::new()
        .session(
            v2::SessionCapabilities::new()
                .prompt(prompt)
                .mcp(mcp)
                .delete(v2::SessionDeleteCapabilities::new())
                .fork(v2::SessionForkCapabilities::new())
                .system_prompt(system_prompt),
        )
        .meta(serde_json::Map::from_iter([(
            SETUP_KEY.to_owned(),
            serde_json::json!({ "methods": crate::setup::EXTENSION_METHODS }),
        )]))
}

/// The ways to sign in, for a client that can open a terminal.
fn auth_methods(view: &ClientView) -> Vec<v2::AuthMethod> {
    use crate::config_options::{
        CYRUP_SETUP_METHOD_DESCRIPTION, CYRUP_SETUP_METHOD_ID, CYRUP_SETUP_METHOD_NAME,
    };
    if !view.auth_terminal {
        return Vec::new();
    }
    let method = v2::AuthMethodTerminal::new(CYRUP_SETUP_METHOD_ID, CYRUP_SETUP_METHOD_NAME)
        .description(CYRUP_SETUP_METHOD_DESCRIPTION.to_string())
        .args(vec![crate::TERMINAL_LOGIN_ARG.to_string()]);
    vec![v2::AuthMethod::Terminal(method)]
}

/// An ID that cannot be one of cyrup's is a session that does not exist, as any other unknown one.
fn known_form(id: &v1::SessionId) -> Result<(), AcpFailure> {
    AcpSessionId::parse(&id.0)
        .map(|_| ())
        .map_err(|_| SessionManager::unknown_session(id))
}

fn first_id(id: &v2::SessionId) -> v1::SessionId {
    v1::SessionId::new(id.0.clone())
}

fn wire(failure: AcpFailure) -> Error {
    project::error(failure.into())
}

/// The commands belong to the answer in v2, and the rest of what follows it in v1 still does.
fn split(follow_up: Vec<v1::SessionUpdate>) -> (Vec<v2::AvailableCommand>, Vec<v2::SessionUpdate>) {
    let mut commands = Vec::new();
    let mut rest = Vec::new();
    for update in follow_up {
        match update {
            v1::SessionUpdate::AvailableCommandsUpdate(update) => {
                commands = project::commands(&update.available_commands);
            }
            update => rest.push(update),
        }
    }
    (commands, project::replay(rest))
}

/// In v2, a key of `_meta` has to start with a domain of whoever made it up.
/// This one has what v1 has as `cyrup`.
const SETUP_KEY: &str = "cyrup.ai/session";
const STEERING_KEY: &str = "cyrup.ai/steering";

/// What a client gets with its request for a session.
struct Given {
    options: Vec<v2::SessionConfigOption>,
    commands: Vec<v2::AvailableCommand>,
    now: Vec<v2::SessionUpdate>,
}

/// The handlers of one connection.
#[derive(Clone)]
struct Front {
    conn: AcpConnection,
}

impl Front {
    fn sessions(&self) -> &Arc<SessionManager> {
        self.conn.sessions()
    }

    /// Set the options that came with the request for a session.
    async fn apply(
        &self,
        id: &v1::SessionId,
        options: &[v2::InitialSessionConfigOption],
        given: &mut Given,
    ) -> Result<(), AcpFailure> {
        for option in options {
            given.options = self.set(id, &option.config_id, &option.value).await?;
        }
        Ok(())
    }

    async fn set(
        &self,
        id: &v1::SessionId,
        option: &v2::SessionConfigId,
        value: &v2::SessionConfigOptionValue,
    ) -> Result<Vec<v2::SessionConfigOption>, AcpFailure> {
        let request = v1::SetSessionConfigOptionRequest::new(
            id.clone(),
            v1::SessionConfigId::new(option.0.clone()),
            project::option_value(value)?,
        );
        let outcome = self.sessions().set_config_option(&request).await?;
        Ok(project::config_options(&outcome.response.config_options))
    }

    async fn new_session(
        &self,
        desk: &Desk,
        request: v2::NewSessionRequest,
        responder: Responder<v2::NewSessionResponse>,
    ) -> Result<(), Error> {
        let made = async {
            let cwd = project::absolute(&request.cwd, "cwd")?;
            let setup = project::Setup::read(
                &request.mcp_servers,
                request.system_prompt.as_ref(),
                request.meta,
            )?;
            let first = v1::NewSessionRequest::new(cwd)
                .mcp_servers(setup.mcp_servers)
                .system_prompt(setup.system_prompt)
                .meta(setup.meta);
            let outcome = self
                .sessions()
                .new_session(&first, self.conn.client())
                .await?;
            let id = outcome.response.session_id;
            let (commands, now) = split(outcome.follow_up);
            let options = outcome.response.config_options.unwrap_or_default();
            let mut given = Given {
                options: project::config_options(&options),
                commands,
                now,
            };
            if let Err(failure) = self.apply(&id, &request.config_options, &mut given).await {
                let _ = self
                    .sessions()
                    .delete_session(&v1::DeleteSessionRequest::new(id.clone()))
                    .await;
                desk.not_opened(&id, || {});
                return Err(failure);
            }
            Ok((id, given))
        };
        match made.await {
            Ok((id, given)) => {
                let response = v2::NewSessionResponse::new(v2::SessionId::new(id.0.clone()))
                    .config_options(given.options.clone())
                    .available_commands(given.commands);
                desk.created(&id, given.now, given.options, || {
                    let _ = responder.respond(response);
                });
                Ok(())
            }
            Err(failure) => responder.respond_with_error(wire(failure)),
        }
    }

    async fn fork_session(
        &self,
        desk: &Desk,
        request: v2::ForkSessionRequest,
        responder: Responder<v2::ForkSessionResponse>,
    ) -> Result<(), Error> {
        let made = async {
            let source = first_id(&request.session_id);
            known_form(&source)?;
            let cwd = project::absolute(&request.cwd, "cwd")?;
            let setup = project::Setup::read(
                &request.mcp_servers,
                request.system_prompt.as_ref(),
                request.meta,
            )?;
            let cursor = request.cursor_id.map(|id| v1::CursorId::new(id.0));
            let first = v1::ForkSessionRequest::new(source, cwd)
                .cursor_id(cursor)
                .mcp_servers(setup.mcp_servers)
                .system_prompt(setup.system_prompt)
                .meta(setup.meta);
            let outcome = self.sessions().fork_session(&first).await?;
            let (commands, now) = split(outcome.follow_up);
            let options = outcome.response.config_options.unwrap_or_default();
            let mut given = Given {
                options: project::config_options(&options),
                commands,
                now,
            };
            self.apply(&outcome.session_id, &request.config_options, &mut given)
                .await?;
            Ok((outcome.session_id, given))
        };
        match made.await {
            Ok((id, given)) => {
                let response = v2::ForkSessionResponse::new(v2::SessionId::new(id.0.clone()))
                    .config_options(given.options.clone())
                    .available_commands(given.commands);
                desk.created(&id, given.now, given.options, || {
                    let _ = responder.respond(response);
                });
                Ok(())
            }
            Err(failure) => responder.respond_with_error(wire(failure)),
        }
    }

    async fn resume_session(
        &self,
        desk: &Desk,
        request: v2::ResumeSessionRequest,
        responder: Responder<v2::ResumeSessionResponse>,
    ) -> Result<(), Error> {
        let id = first_id(&request.session_id);
        let wants_history = match request.replay_from {
            None => false,
            Some(v2::ReplayFrom::Start(_)) => true,
            Some(_) => {
                let message = "replayFrom can only be start".to_owned();
                return responder.respond_with_error(wire(AcpFailure::InvalidParams { message }));
            }
        };
        if !desk.open(&id) {
            let error = Error::invalid_request().data("This session is being resumed already");
            return responder.respond_with_error(error);
        }
        let opened = async {
            known_form(&id)?;
            let cwd = project::absolute(&request.cwd, "cwd")?;
            let setup = project::Setup::read(
                &request.mcp_servers,
                request.system_prompt.as_ref(),
                request.meta,
            )?;
            let first = v1::LoadSessionRequest::new(id.clone(), cwd)
                .mcp_servers(setup.mcp_servers)
                .system_prompt(setup.system_prompt)
                .meta(setup.meta);
            let LoadOutcome {
                replay,
                response,
                follow_up,
                ..
            } = self.sessions().prepare_reopen(&first).await?;
            let (commands, mut now) = split(follow_up);
            let has_info = now
                .iter()
                .any(|update| matches!(update, v2::SessionUpdate::SessionInfoUpdate(_)));
            if !has_info {
                let info = crate::config_options::session_info_update(None, None);
                now.extend(project::replay(vec![info]));
            }
            let options = response.config_options.unwrap_or_default();
            let mut given = Given {
                options: project::config_options(&options),
                commands,
                now,
            };
            self.apply(&id, &request.config_options, &mut given).await?;
            let keys = match self.sessions().get(&id).await {
                Some(runtime) => runtime.session().await.remembered_prompts().await,
                None => Vec::new(),
            };
            Ok((replay, given, keys))
        };
        match opened.await {
            Ok((replay, given, keys)) => {
                let response = v2::ResumeSessionResponse::new()
                    .config_options(given.options.clone())
                    .available_commands(given.commands);
                let opening = Opening {
                    history: wants_history.then(|| project::replay(replay)),
                    now: given.now,
                    options: given.options,
                    keys,
                };
                desk.opened(&id, opening, || {
                    let _ = responder.respond(response);
                });
            }
            Err(failure) => desk.not_opened(&id, || {
                let _ = responder.respond_with_error(wire(failure));
            }),
        }
        Ok(())
    }
}

/// The part of the connection that speaks protocol v2.
#[allow(clippy::too_many_lines)]
pub(crate) fn agent(conn: AcpConnection) -> impl ConnectTo<Client> {
    let front = Front { conn };
    let init = front.clone();
    let new_session = front.clone();
    let resume_session = front.clone();
    let fork_session = front.clone();
    let close_session = front.clone();
    let delete_session = front.clone();
    let list_sessions = front.clone();
    let prompt = front.clone();
    let set_option = front.clone();
    let cancel = front.clone();
    let extension = front;

    Agent
        .v2()
        .name("cyrup-acp")
        .on_receive_request(
            async move |req: v2::InitializeRequest, responder, _cx: ConnectionTo<Client>| {
                let view = init
                    .conn
                    .record_client(ClientView::from_second(&req))
                    .clone();
                let info = v2::Implementation::new(AGENT_NAME, AGENT_VERSION);
                responder.respond(
                    v2::InitializeResponse::new(ProtocolVersion::V2, info)
                        .capabilities(capabilities())
                        .auth_methods(auth_methods(&view))
                        .meta(serde_json::Map::from_iter([(
                            STEERING_KEY.to_owned(),
                            serde_json::json!({ "supported": true }),
                        )])),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: v2::LoginAuthRequest, responder, _cx: ConnectionTo<Client>| {
                // A person signs in with the terminal, and then there is nothing left to do here.
                if &*req.method_id.0 == crate::config_options::CYRUP_SETUP_METHOD_ID {
                    return responder.respond(v2::LoginAuthResponse::new());
                }
                let message = format!("Unknown methodId: {}", req.method_id.0);
                responder.respond_with_error(wire(AcpFailure::InvalidParams { message }))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |_req: v2::LogoutAuthRequest,
                        responder: Responder<v2::LogoutAuthResponse>,
                        _cx: ConnectionTo<Client>| {
                // cyrup can be signed in to many providers, and does not guess which one is meant.
                let message = "Sign out with /logout in cyrup's own terminal".to_owned();
                responder.respond_with_error(wire(AcpFailure::Internal { message }))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: v2::NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                let front = new_session.clone();
                let desk = front.sessions().attach_second(&cx);
                cx.spawn(async move { front.new_session(&desk, req, responder).await })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: v2::ResumeSessionRequest, responder, cx: ConnectionTo<Client>| {
                let front = resume_session.clone();
                let desk = front.sessions().attach_second(&cx);
                if desk.is_subagent(&first_id(&req.session_id)) {
                    return responder.respond_with_error(not_for_subagents());
                }
                cx.spawn(async move { front.resume_session(&desk, req, responder).await })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: v2::ForkSessionRequest, responder, cx: ConnectionTo<Client>| {
                let front = fork_session.clone();
                let desk = front.sessions().attach_second(&cx);
                if desk.is_subagent(&first_id(&req.session_id)) {
                    return responder.respond_with_error(not_for_subagents());
                }
                cx.spawn(async move { front.fork_session(&desk, req, responder).await })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: v2::CloseSessionRequest,
                        responder: Responder<v2::CloseSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let front = close_session.clone();
                let desk = front.sessions().attach_second(&cx);
                let id = first_id(&req.session_id);
                if desk.is_subagent(&id) {
                    return responder.respond_with_error(not_for_subagents());
                }
                let stopped = desk.stop(&id);
                cx.spawn(async move {
                    if stopped.await {
                        let close = v1::CloseSessionRequest::new(id.clone());
                        let closed = front.sessions().close_session(&close).await;
                        desk.closed(&id);
                        if let Err(failure) = closed {
                            return responder.respond_with_error(wire(failure));
                        }
                    }
                    responder.respond(v2::CloseSessionResponse::new())
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: v2::DeleteSessionRequest,
                        responder: Responder<v2::DeleteSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let front = delete_session.clone();
                let desk = front.sessions().attach_second(&cx);
                let id = first_id(&req.session_id);
                if desk.is_subagent(&id) {
                    return responder.respond_with_error(not_for_subagents());
                }
                let stopped = desk.stop(&id);
                cx.spawn(async move {
                    stopped.await;
                    let delete = v1::DeleteSessionRequest::new(id.clone());
                    let deleted = front.sessions().delete_session(&delete).await;
                    desk.closed(&id);
                    match deleted {
                        Ok(_) => responder.respond(v2::DeleteSessionResponse::new()),
                        Err(failure) => responder.respond_with_error(wire(failure)),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: v2::ListSessionsRequest,
                        responder: Responder<v2::ListSessionsResponse>,
                        cx: ConnectionTo<Client>| {
                let front = list_sessions.clone();
                cx.spawn(async move {
                    let cwd = req.cwd.as_ref().map(|cwd| project::absolute(cwd, "cwd"));
                    let page = cwd.transpose().and_then(|cwd| {
                        let cursor = req.cursor.as_ref().map(|cursor| &*cursor.0);
                        front.sessions().list_page(cwd.as_deref(), cursor)
                    });
                    match page.map(project::carry) {
                        Ok(Some(page)) => responder.respond(page),
                        Ok(None) => responder.respond_with_internal_error("unreadable sessions"),
                        Err(failure) => responder.respond_with_error(wire(failure)),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: v2::PromptRequest, responder, cx: ConnectionTo<Client>| {
                let desk = prompt.sessions().attach_second(&cx);
                desk.prompt(req, responder, embedded_context())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: v2::SetSessionConfigOptionRequest,
                        responder: Responder<v2::SetSessionConfigOptionResponse>,
                        cx: ConnectionTo<Client>| {
                let front = set_option.clone();
                let desk = front.sessions().attach_second(&cx);
                let id = first_id(&req.session_id);
                if desk.is_subagent(&id) {
                    return responder.respond_with_error(not_for_subagents());
                }
                if !desk.is_open(&id) {
                    return responder
                        .respond_with_error(wire(SessionManager::unknown_session(&id)));
                }
                cx.spawn(async move {
                    match front.set(&id, &req.config_id, &req.value).await {
                        Ok(options) => {
                            desk.options_changed(&id, &options);
                            responder.respond(v2::SetSessionConfigOptionResponse::new(options))
                        }
                        Err(failure) => responder.respond_with_error(wire(failure)),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notif: v2::CancelSessionNotification, cx: ConnectionTo<Client>| {
                let desk = cancel.sessions().attach_second(&cx);
                desk.cancel(&first_id(&notif.session_id));
                Ok::<_, Error>(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        // Last, for cyrup's own requests and for what nobody serves.
        .on_receive_request(
            async move |req: UntypedMessage,
                        responder: Responder<serde_json::Value>,
                        cx: ConnectionTo<Client>| {
                let front = extension.clone();
                cx.spawn(async move {
                    let sessions = front.sessions();
                    match sessions.extension_request(&req.method, &req.params).await {
                        Some(Ok(answer)) => responder.respond(answer),
                        Some(Err(failure)) => responder.respond_with_error(wire(failure)),
                        None => responder.respond_with_error(method_not_found(&req.method)),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
}
