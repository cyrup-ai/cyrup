//! The stdio transport bootstrap, the `Agent` builder chain, and handler registration.
//!
//! `ACP-003` and `ACP-023`. Port of pi-acp v0.0.33 `src/index.ts`'s `ndJsonStream(...)` +
//! `new AgentSideConnection(agent, stream)` pair and of the handler table at the head of
//! `src/acp/agent.ts`'s `class PiAcpAgent`.
//!
//! # What an unserved method is answered (`ACP-014`)
//!
//! `agent_client_protocol::Agent` is a **role marker with no trait to implement**, so there is no
//! compiler check that the handler set is complete. A request no handler claims reaches the
//! incoming actor's last resort, `counterpart.default_handle_dispatch_from`
//! (`agent-client-protocol` 2.1.0 `src/jsonrpc/incoming_actor.rs`) — and for an agent the
//! counterpart is `Client`, whose default declines with `retry: false` (`src/role/acp.rs`), so the
//! actor answers the SDK's own `method_not_found` at once. (`Agent`'s default, which retains a
//! message carrying a `sessionId` and retries it as dynamic handlers are added, is the one a
//! CLIENT's connection consults; it is not on this side, and an earlier reading of it as this side's
//! is what this section used to warn about.) Measured over the stdio transport, when
//! nothing served it: `session/close` was answered `-32601`, `"Method not found"`, data `"session/close"`.
//!
//! **A request that is sent before `initialize` is answered** never gets this far: the SDK refuses it
//! with `-32600`, as the protocol asks the client to wait. SDK 2.1.0 let it through.
//!
//! The schema declares 17 agent methods, `session/fork` with an unstable feature (`AGENT_METHOD_NAMES`, `agent-client-protocol-schema`
//! 1.26.1 `src/v1/agent.rs`; [`schema_agent_methods`]); this port serves thirteen, `session/cancel`
//! among them a notification, and declines [`DECLINED_METHODS`]. pi-acp v0.0.33 serves none of the
//! four either, and its SDK (`@agentclientprotocol/sdk` 0.26.0, `AgentSideConnection`'s request
//! switch) answers each — and any method it does not know, pi-acp defining no `extMethod` — with
//! `RequestError.methodNotFound(method)`: `-32601`, message `"Method not found": <method>`, data
//! `{ method }`. So the chain ends in a catch-all that answers exactly that ([`method_not_found`]):
//! **parity** in code, message and data, where the SDK's default differed in the last two. An
//! unserved notification is dropped by the same `Client` default (`Ignoring unhandled
//! notification`), as that SDK drops it. The guard that makes declining a method a decision rather
//! than an accident is `cyrup-it`'s `every_agent_method_the_schema_declares_is_answered`.
//!
//! # Why request handlers never receive `ConnectionTo<Client>`
//!
//! ADR-0028 F2: `ConnectionTo::send_notification` is **synchronous** — it enqueues on an `mpsc` and
//! returns `Result<(), Error>` with no `.await` — so the natural port of pi-acp's
//! `setTimeout(() => cx.sessionUpdate(...), 0)` deferral ("just call `send_notification` at the end
//! of the handler, then respond") writes the notification FIRST, and Zed drops updates for a
//! `sessionId` it has not yet been told about. There is no timer left to accidentally save you.
//!
//! The fix is a **visibility rule**: the pure handler functions in [`crate::sessions`] and
//! [`crate::commands`] return [`crate::HandlerOutcome`] and are never handed `cx`; this module,
//! which does hold `cx`, responds first and drains `follow_up` second. Do not "just pass `cx` in so
//! we can send the update inline" — that undoes the invariant silently at runtime.

use std::sync::{Arc, OnceLock};

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::schema::{
    AuthenticateRequest, AuthenticateResponse, CancelNotification, CloseSessionRequest,
    DeleteSessionRequest, ForkSessionRequest, Implementation, InitializeRequest,
    InitializeResponse, ListSessionsRequest, LoadSessionRequest, NewSessionRequest, PromptRequest,
    ResumeSessionRequest, SetSessionConfigOptionRequest, SetSessionModeRequest,
};
use agent_client_protocol::v1::{ConnectionTo, Responder};
use agent_client_protocol::{Agent, Client, ConnectTo, UntypedMessage};

use crate::error::AcpError;
use crate::sessions::{AcpHost, SessionManager};
use crate::status::ClientFeatures;

/// The agent methods the schema declares that this port does not serve, answered
/// [`method_not_found`] as pi-acp v0.0.33 answers them (`ACP-014`): it has no handler for any of
/// them (`src/acp/agent.ts`), so its SDK answers `-32601`. None is advertised in
/// `agentCapabilities`, so only a client that ignores capabilities sends one.
pub const DECLINED_METHODS: [&str; 4] = [
    "logout",
    "auth/status",
    "session/options",
    "session/set_title",
];

/// The agent methods the schema declares that are notifications, not requests: served by an
/// `on_receive_notification` handler, so a REQUEST of that name is answered [`method_not_found`],
/// as pi-acp's SDK answers it (its request switch has no `session/cancel` arm).
pub const NOTIFICATION_METHODS: [&str; 1] = ["session/cancel"];

/// Every agent method the schema compiled into this build declares — `AGENT_METHOD_NAMES`,
/// serialized, so a method the schema adds (or an `unstable_*` feature switches on) is in this list
/// without anyone writing it down. Read by the `ACP-014` completeness guard.
#[must_use]
pub fn schema_agent_methods() -> Vec<String> {
    let names = serde_json::to_value(agent_client_protocol::v1::schema::AGENT_METHOD_NAMES)
        .unwrap_or_default();
    names
        .as_object()
        .map(|fields| {
            fields
                .values()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// The answer to a request no handler serves (`ACP-014`): pi-acp's SDK's
/// `RequestError.methodNotFound(method)` (`@agentclientprotocol/sdk` 0.26.0 `dist/acp.js`), byte for
/// byte — code `-32601`, message `"Method not found": <method>`, data `{ "method": <method> }`.
#[must_use]
pub fn method_not_found(method: &str) -> agent_client_protocol::Error {
    agent_client_protocol::Error::new(-32601, format!("\"Method not found\": {method}"))
        .data(serde_json::json!({ "method": method }))
}

/// The agent identity advertised in `initialize`'s `agentInfo` (`ACP-051`).
///
/// Port of pi-acp v0.0.33 `agent.ts`'s `agentInfo` literal, whose `name`/`version` came from
/// `readNearestPackageJson`'s six-level directory walk with two `??` fallbacks. Rust bakes identity
/// in at compile time, so the walk and **both** fallbacks are cut: a `.unwrap_or("cyrup")` here
/// would be dead code asserting an impossible failure. This also removes the last filesystem read
/// from `initialize`, making it a pure function of the request.
///
/// # [CYRUP-DELTA] — the product's name, not the crate's
///
/// **What differs.** This is the literal `"cyrup"`, not `env!("CARGO_PKG_NAME")` (which is
/// `cyrup-acp`). `ACP-051`'s verify reads `agentInfo.name == "cyrup"` and this string is what a Zed
/// user sees in the agent picker: the adapter crate is an implementation detail of the product, and
/// naming the crate there tells the user about cyrup's source layout rather than about the agent
/// they are talking to. The **version** stays `CARGO_PKG_VERSION`, which is the workspace version
/// and is therefore the product's.
///
/// **What it costs.** A reader who greps for the crate name will not find it in the wire frames;
/// [`AGENT_VERSION`]'s provenance is unchanged.
pub const AGENT_NAME: &str = "cyrup";
/// See [`AGENT_NAME`].
pub const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Clamp a requested protocol version onto the one this agent serves (`ACP-050`).
///
/// Port of pi-acp v0.0.33 `agent.ts`'s
/// `protocolVersion: requested === supportedVersion ? requested : supportedVersion`. Every non-1
/// request is answered with 1; there is no error path, and a client that cannot live with 1 is
/// expected to disconnect itself.
///
/// It is a **named total function with its own test** rather than an inline ternary on purpose: the
/// ternary reads as dead code and simplifies to `protocolVersion: requested`, and a maintainer
/// making that simplification introduces a silent protocol lie.
///
/// # [CYRUP-DELTA] — the SDK narrows the clamp's domain
///
/// **What differs.** `InitializeRequest.protocol_version` carries no `DefaultOnError`, so a value
/// outside `u16` or of the wrong JSON type fails deserialization and the whole request is rejected,
/// where pi-acp clamped it to 1.
///
/// **What it costs.** A client sending `"protocolVersion": "1.0.0"` gets a parse error instead of a
/// graceful downgrade. The divergence is imposed by the schema crate and cannot be closed from a
/// handler; it is recorded so a later reader does not file it as a port defect.
#[must_use]
pub fn clamp_protocol_version(_requested: ProtocolVersion) -> ProtocolVersion {
    ProtocolVersion::V1
}

/// What the `initialize` handler learned about the peer, for every later handler to read.
///
/// ADR-0028 §5 rejects connection typestate for this and prescribes exactly this shape. The reason
/// is mechanical: the SDK's `Builder` registers every handler **before** `connect_to` is awaited
/// and `ChainedHandler` dispatches to whichever link claims a message for the connection's entire
/// life, so there is no ownership path along which the compiler could withhold `session/new` until
/// `initialize` has been answered. Worse, a "state-gated" handler that declined would return
/// `Handled::No { retry: .. }` and the request would be retained and retried — a hang.
///
/// So it is a runtime check: a `OnceLock` set once by `initialize` and read by the others.
#[derive(Clone, Debug)]
pub struct ClientView {
    /// The version this connection settled on — always [`ProtocolVersion::V1`] today, kept as a
    /// field so `ACP-050`'s clamp has an observable result.
    pub protocol_version: ProtocolVersion,
    /// `ClientCapabilities.auth.terminal` — the **typed** negotiation 2.1.0 added, which is what
    /// pi-acp's `_meta["terminal-auth"]` probe stood in for (`ACP-012`).
    pub auth_terminal: bool,
    /// `clientCapabilities._meta["terminal-auth"] === true` — the legacy Zed probe. A **strict**
    /// boolean-true test, as upstream's `=== true` is, so a truthy non-boolean does not qualify.
    pub terminal_auth_meta: bool,
    /// `ClientCapabilities.terminal` — whether the client serves the `terminal/*` family.
    pub terminal: bool,
    /// Whether the client advertised **form-mode** `elicitation`, which `ACP-147` needs for
    /// `UiKind::Input` and `UiKind::Editor`.
    ///
    /// # [CYRUP-DELTA] — the half of the capability that is read is the half that is used
    ///
    /// **What differs.** `ElicitationCapabilities` has two independent halves, `form` and `url`,
    /// and everything [`crate::permission`] sends is a form. Reading `elicitation.is_some()` — as
    /// this field did before integration — sends a form request to a client that advertised only
    /// `{"elicitation": {"url": {}}}`.
    ///
    /// **What it costs.** Nothing, now: a client with URL-only elicitation takes
    /// [`crate::permission`]'s unsupported-dialog fallback chunk and the guest gets
    /// `Text(None)`, which is what it would have got from the declined form anyway — minus one
    /// wasted round trip and plus the chunk that tells the user why.
    pub elicitation: bool,
    /// Whether the client advertised `elicitation.url`: it can ask the person to open a page.
    pub elicitation_links: bool,
    /// `ClientCapabilities.session.{notices, compaction}` — whether [`crate::status`] may use the
    /// updates made for them, or has to write into the answer.
    pub features: ClientFeatures,
}

impl Default for ClientView {
    /// A view for a peer that has told us nothing: protocol v1 and every capability off.
    ///
    /// `ProtocolVersion` has no `Default` in the schema crate — deliberately, since "version zero"
    /// is not a sensible default — so this is written out rather than derived, and the value is the
    /// one [`clamp_protocol_version`] would produce for any request.
    fn default() -> Self {
        Self {
            protocol_version: ProtocolVersion::V1,
            auth_terminal: false,
            terminal_auth_meta: false,
            terminal: false,
            elicitation: false,
            elicitation_links: false,
            features: ClientFeatures::default(),
        }
    }
}

impl ClientView {
    /// Project the client's `initialize` payload. Pure, so `ACP-012`/`ACP-054`'s gating is
    /// table-testable with no connection.
    #[must_use]
    pub fn from_request(req: &InitializeRequest) -> Self {
        let caps = &req.client_capabilities;
        let meta_flag = |name: &str| {
            caps.meta
                .as_ref()
                .and_then(|m| m.get(name))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        };
        let session = caps.session.as_ref();
        Self {
            protocol_version: clamp_protocol_version(req.protocol_version),
            auth_terminal: caps.auth.terminal,
            // Upstream's `=== true`: `Value::as_bool` yields `None` for a truthy non-boolean, so a
            // `"terminal-auth": 1` does NOT qualify. Reproducing the strictness matters — it is the
            // difference between emitting a legacy `_meta` shim to a client that asked for it and
            // emitting it to one that merely mentioned the key.
            terminal_auth_meta: meta_flag("terminal-auth"),
            terminal: caps.terminal,
            // `.form`, not `.is_some()` — see the field's doc.
            elicitation: caps.elicitation.as_ref().is_some_and(|e| e.form.is_some()),
            elicitation_links: caps.elicitation.as_ref().is_some_and(|e| e.url.is_some()),
            features: ClientFeatures {
                notices: session.is_some_and(|s| s.notices.is_some()),
                compaction: session.is_some_and(|s| s.compaction.is_some()),
                config_options: session.is_some_and(|s| s.config_options.is_some()),
                terminal_output: meta_flag("terminal_output"),
                subagents: caps.subagents.is_some(),
                cursors: session.is_some_and(|s| s.cursors.is_some()),
                whole_messages: false,
            },
        }
    }
}

/// Everything one ACP connection owns. Cloned into each registered handler.
///
/// One live session per connection, structurally: [`SessionManager`] holds one slot, because
/// `AgentSessionRuntime` is a one-slot replacer and the native-extension host-services slots are
/// first-write-wins `OnceLock`s shared across a factory (gap-analysis 15 §1). See
/// [`crate::sessions`] for what that costs.
#[derive(Clone)]
pub struct AcpConnection {
    /// Set once by `initialize`; `None` until then. See [`ClientView`].
    client: Arc<OnceLock<ClientView>>,
    sessions: Arc<SessionManager>,
}

impl AcpConnection {
    /// Build a connection over `host`, which supplies the session-building capability that lives in
    /// the `cyrup` binary. See [`AcpHost`].
    #[must_use]
    pub fn new(host: Arc<dyn AcpHost>) -> Self {
        let sessions = Arc::new(SessionManager::new(host));
        Self {
            // One cell, two readers — see `SessionManager::client_cell`.
            client: sessions.client_cell(),
            sessions,
        }
    }

    /// What `initialize` recorded, or `None` if the client has not sent it yet.
    #[must_use]
    pub fn client(&self) -> Option<&ClientView> {
        self.client.get()
    }

    /// The one-live-session manager.
    #[must_use]
    pub fn sessions(&self) -> &Arc<SessionManager> {
        &self.sessions
    }

    /// Record what `initialize` learned. Idempotent by construction: a second `initialize` on the
    /// same connection does not change the view.
    ///
    /// **`ACP-Q`-adjacent decision, recorded here:** a second `initialize` is answered normally
    /// rather than erroring, matching pi-acp (which keeps no such state at all and simply answers
    /// again). The cost is that a client that re-negotiates capabilities mid-connection is answered
    /// with the FIRST view's gating — which is strictly safer than letting a later `initialize`
    /// widen what the agent will emit to a client that has already been told otherwise.
    pub(crate) fn record_client(&self, view: ClientView) -> &ClientView {
        // `get_or_init` cannot re-enter, so the closure runs at most once.
        self.client.get_or_init(|| view)
    }
}

/// Serve ACP on the process's stdin/stdout until the client closes the connection (`ACP-003`).
///
/// `agent_client_protocol::Stdio::new()` is the transport upstream had to hand-roll with
/// `ndJsonStream` because Node gives it no stdio transport; here it is one value.
///
/// # [CYRUP-DELTA] — the stdin reader thread is not cancellable
///
/// **What differs.** `Stdio::connect_to` wraps `std::io::stdin()` in `blocking::Unblock`, which
/// parks a thread of the `blocking` pool inside `read(2)`. A clean EOF returns from that read and
/// the connection ends normally (verified against the Architecture phase's probe), but a teardown
/// initiated while stdin is still open cannot cancel the parked thread.
///
/// **What it costs.** Any teardown path other than EOF must simply **return from `main`** rather
/// than await the reader — a `join` on it would hang until the client happened to write. `ACP-005`
/// (EOF) and `ACP-023` (signals) are both written to that rule, and this is why `ACP-023`'s
/// watcher exits the process itself rather than unwinding through here.
///
/// # `ACP-005` — the live session is disposed when the transport ends
///
/// Stdin EOF is the ACP host's NORMAL termination (the editor quit, or the user closed the project
/// window), and it arrives here as `connect_to` simply returning. [`serve`] therefore calls
/// [`SessionManager::shutdown`] on **every** exit path out of `connect_to`, before the result is
/// propagated — pi-acp's `stdin.on('end') | stdin.on('close') → shutdown()`, which is
/// `agent.dispose()` then `process.exit(0)` (`src/index.ts:54-69` → `agent.ts:129-130` →
/// `session.ts:155 disposeAll()`).
///
/// # Errors
///
/// [`AcpError::Transport`] for a real transport fault. A client that closes the pipe is **not** a
/// fault — see `run_acp_dispatch` in `crates/cyrup/src/run.rs`, which is the function that calls
/// this one, and which applies `ACP-004`'s broken-pipe rule before this error escapes.
pub async fn serve_stdio(host: Arc<dyn AcpHost>) -> Result<(), AcpError> {
    serve(host, agent_client_protocol::Stdio::new()).await
}

/// [`serve_stdio`] over an arbitrary transport, so `cyrup-it` can drive a pipe pair without
/// spawning a process and the handler table can be exercised in one place.
///
/// Owns `ACP-005`'s teardown for both entry points — see [`serve_stdio`]'s doc.
///
/// # Errors
///
/// [`AcpError::Transport`], exactly as [`serve_stdio`]; the shutdown runs first either way.
pub async fn serve(
    host: Arc<dyn AcpHost>,
    transport: impl ConnectTo<Agent> + 'static,
) -> Result<(), AcpError> {
    let conn = AcpConnection::new(host);

    // The builder chain. Every handler below is registered for the life of the connection; see the
    // module docs for what an unserved method is answered.
    let init = conn.clone();
    let authenticate = conn.clone();
    let new_session = conn.clone();
    let load_session = conn.clone();
    let resume_session = conn.clone();
    let fork_session = conn.clone();
    let close_session = conn.clone();
    let list_sessions = conn.clone();
    let delete_session = conn.clone();
    let prompt = conn.clone();
    let set_mode = conn.clone();
    let set_config = conn.clone();
    let cancel = conn.clone();
    let extension = conn.clone();

    let second = crate::v2::agent(conn.clone());
    let first = Agent
        .v1()
        .name("cyrup-acp")
        // ---- initialize ---------------------------------------------------------------------
        .on_receive_request(
            async move |req: InitializeRequest, responder, _cx: ConnectionTo<Client>| {
                let view = init.record_client(ClientView::from_request(&req)).clone();
                // `ACP-053` — the env read is the one impure part of the advertisement, so it is
                // performed HERE and the predicate that judges it
                // ([`crate::config_options::embedded_context_enabled`]) stays pure and
                // table-testable.
                let embedded_context = crate::config_options::embedded_context_enabled(
                    std::env::var(crate::config_options::EMBEDDED_CONTEXT_ENV)
                        .ok()
                        .as_deref(),
                );
                responder.respond(
                    InitializeResponse::new(view.protocol_version)
                        // `ACP-052` / `ACP-053` — the four capability blocks.
                        .agent_capabilities(crate::config_options::agent_capabilities(
                            embedded_context,
                        ))
                        // `ACP-010` / `ACP-011` / `ACP-012` / `ACP-054` — one terminal method, plus
                        // the legacy `_meta["terminal-auth"]` shim gated on the strict probe and
                        // suppressed by the typed `auth.terminal` negotiation.
                        .auth_methods(crate::config_options::auth_methods(&view))
                        .agent_info(Implementation::new(AGENT_NAME, AGENT_VERSION))
                        .meta(serde_json::Map::from_iter([(
                            "steering".to_owned(),
                            serde_json::json!({ "supported": true }),
                        )])),
                )
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- authenticate -------------------------------------------------------------------
        .on_receive_request(
            async move |_req: AuthenticateRequest, responder, _cx: ConnectionTo<Client>| {
                // `ACP-014` — a successful no-op, answered inline because it is short and
                // non-blocking (unlike `session/new` and `session/prompt`). Port of pi-acp v0.0.33
                // `agent.ts`'s `authenticate`, which ignores its params INCLUDING `methodId` and
                // returns success: terminal auth happens out of band, so by the time a client calls
                // this there is nothing to do. **It must not error** — Zed calls it after the
                // terminal flow and an error reads as a failed login.
                let _ = &authenticate;
                responder.respond(AuthenticateResponse::new())
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/new --------------------------------------------------------------------
        .on_receive_request(
            async move |req: NewSessionRequest, responder, cx: ConnectionTo<Client>| {
                let sessions = Arc::clone(new_session.sessions());
                sessions.attach(&cx);
                let view = new_session.client().cloned();
                // `ACP-057` — build OFF the dispatch loop. Awaiting the build inline blocks every
                // other method, including `session/cancel`, for the whole of it.
                let out = cx.clone();
                cx.spawn(async move {
                    let outcome = sessions.new_session(&req, view.as_ref()).await;
                    crate::respond_then_notify(outcome, responder, &out)
                })?;
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/load -------------------------------------------------------------------
        .on_receive_request(
            async move |req: LoadSessionRequest, responder, cx: ConnectionTo<Client>| {
                // `ACP-217` — the replay must be on the wire BEFORE the response and the command
                // advertisement AFTER it, which `crate::respond_then_notify` cannot express (it
                // writes the response first, by construction, which is right for `session/new`).
                // `handle_load` is `session/load`'s own driver; see its doc.
                let sessions = Arc::clone(load_session.sessions());
                sessions.attach(&cx);
                sessions.handle_load(req, responder, cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/resume -----------------------------------------------------------------
        .on_receive_request(
            async move |req: ResumeSessionRequest, responder, cx: ConnectionTo<Client>| {
                // As `session/load`, without the replay. See `SessionManager::handle_resume`.
                let sessions = Arc::clone(resume_session.sessions());
                sessions.attach(&cx);
                sessions.handle_resume(req, responder, cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/fork -------------------------------------------------------------------
        .on_receive_request(
            async move |req: ForkSessionRequest, responder, cx: ConnectionTo<Client>| {
                let sessions = Arc::clone(fork_session.sessions());
                sessions.attach(&cx);
                sessions.handle_fork(req, responder, cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/close ------------------------------------------------------------------
        .on_receive_request(
            async move |req: CloseSessionRequest, responder, cx: ConnectionTo<Client>| {
                let sessions = Arc::clone(close_session.sessions());
                sessions.attach(&cx);
                let out = cx.clone();
                cx.spawn(async move {
                    let outcome = sessions.close_session(&req).await;
                    crate::respond_then_notify(outcome, responder, &out)
                })?;
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/list -------------------------------------------------------------------
        .on_receive_request(
            async move |req: ListSessionsRequest, responder, cx: ConnectionTo<Client>| {
                let sessions = Arc::clone(list_sessions.sessions());
                sessions.attach(&cx);
                let out = cx.clone();
                cx.spawn(async move {
                    let outcome = sessions.list_sessions(&req).await;
                    crate::respond_then_notify(outcome, responder, &out)
                })?;
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/delete -----------------------------------------------------------------
        .on_receive_request(
            async move |req: DeleteSessionRequest, responder, cx: ConnectionTo<Client>| {
                let sessions = Arc::clone(delete_session.sessions());
                sessions.attach(&cx);
                let out = cx.clone();
                cx.spawn(async move {
                    let outcome = sessions.delete_session(&req).await;
                    crate::respond_then_notify(outcome, responder, &out)
                })?;
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/prompt -----------------------------------------------------------------
        .on_receive_request(
            async move |req: PromptRequest, responder, cx: ConnectionTo<Client>| {
                // `ACP-121`/`ACP-153` — the responder is MOVED into the turn, which owns it until
                // `AgentSettled`. Nothing here awaits the turn: `ACP-123`'s interleaving test
                // asserts that a `session/cancel` issued straight after this is dispatched BEFORE
                // the prompt response, which is only true if this handler returns immediately.
                let sessions = Arc::clone(prompt.sessions());
                sessions.attach(&cx);
                sessions.dispatch_prompt(req, responder, cx)
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/set_mode ---------------------------------------------------------------
        .on_receive_request(
            async move |req: SetSessionModeRequest, responder, cx: ConnectionTo<Client>| {
                let sessions = Arc::clone(set_mode.sessions());
                sessions.attach(&cx);
                // `ACP-079` — the setters do real blocking work and must leave the dispatch loop.
                let out = cx.clone();
                cx.spawn(async move {
                    let outcome = sessions.set_mode(&req).await;
                    crate::respond_then_notify(outcome, responder, &out)
                })?;
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/set_config_option ------------------------------------------------------
        .on_receive_request(
            async move |req: SetSessionConfigOptionRequest, responder, cx: ConnectionTo<Client>| {
                let sessions = Arc::clone(set_config.sessions());
                sessions.attach(&cx);
                let out = cx.clone();
                cx.spawn(async move {
                    let outcome = sessions.set_config_option(&req).await;
                    crate::respond_then_notify(outcome, responder, &out)
                })?;
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        // ---- session/cancel (a notification, not a request) ----------------------------------
        .on_receive_notification(
            async move |notif: CancelNotification, _cx: ConnectionTo<Client>| {
                // `ACP-123` — cancel is idempotent and never answers anything itself; the
                // `stopReason: "cancelled"` is produced by the turn's own settle (`ACP-121`).
                cancel.sessions().request_cancel(&notif.session_id);
                Ok::<_, agent_client_protocol::Error>(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        // ---- everything else (`ACP-014`) ------------------------------------------------------
        // LAST, so it sees only what every handler above declined. cyrup's own requests
        // (`crate::setup::EXTENSION_METHODS`) are served here; any other is answered as
        // pi-acp's SDK answers a method it does not serve, rather than with the Rust SDK's own
        // `method_not_found`, whose message and data differ. See the module docs.
        .on_receive_request(
            async move |req: UntypedMessage,
                        responder: Responder<serde_json::Value>,
                        cx: ConnectionTo<Client>| {
                let method = req.method.as_str();
                if method != crate::setup::STEER_METHOD
                    && !crate::setup::EXTENSION_METHODS.contains(&method)
                {
                    return responder.respond_with_error(method_not_found(&req.method));
                }
                let sessions = Arc::clone(extension.sessions());
                cx.spawn(async move {
                    match sessions.extension_request(&req.method, &req.params).await {
                        Some(Ok(answer)) => responder.respond(answer),
                        Some(Err(failure)) => responder.respond_with_error(failure.into()),
                        None => responder.respond_with_error(method_not_found(&req.method)),
                    }
                })
            },
            agent_client_protocol::on_receive_request!(),
        );

    // The client's `initialize` says which of the two gets the connection. Whoever does not ask for v2
    // talks to the v1 agent, with nothing in between.
    let served = Agent
        .protocol_router()
        .with_v1(first)
        .with_v2(second)
        .connect_to(crate::handshake::Handshake(transport))
        .await
        .map_err(AcpError::Transport);

    // `ACP-005` — the teardown, on EVERY exit path out of the transport, before the result is
    // propagated. This is deliberately the shape of `run_rpc_dispatch`
    // (`crates/cyrup/src/run.rs`), which disposes unconditionally and only then applies `?` to what
    // the mode returned: the client closing the pipe is the normal termination here, so a session
    // must not survive it un-disposed, and a genuine transport fault must not skip the teardown
    // either. Without this call `AgentSessionRuntime::dispose` never runs on the EOF path, so no
    // `session_shutdown{reason:"quit"}` is emitted to any extension and `session_cancel` never
    // fires — leaving one orphaned `setsid` process group per still-running background command,
    // per editor quit.
    //
    // It lives HERE rather than in `run_acp_dispatch` because `conn` — and therefore the
    // `SessionManager` holding the live slot — is owned by this function; the alternative
    // (`serve` handing the `Arc<SessionManager>` back so the binary can call it) would put the
    // obligation on every future caller instead of discharging it once.
    //
    // `SessionManager::shutdown` is idempotent and a no-op with nothing live, so the `ACP-004`
    // hang-up arm and a clean EOF reach it identically and neither has to agree with the other
    // about who owns the teardown.
    conn.sessions().shutdown().await;

    served
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{AuthCapabilities, ClientCapabilities, Meta};

    /// ACP-050 — every requested version maps to V1, and the function is total over `u16`.
    #[test]
    fn every_requested_protocol_version_clamps_to_v1() {
        for raw in [0u16, 1, 2, 65535] {
            assert_eq!(
                clamp_protocol_version(ProtocolVersion::from(raw)),
                ProtocolVersion::V1,
                "requested {raw}"
            );
        }
        assert_eq!(ProtocolVersion::V1.as_u16(), 1);
    }

    /// ACP-051 — `agentInfo` is compile-time identity, with no filesystem read and no fallback.
    #[test]
    fn agent_info_is_compile_time_identity() {
        assert_eq!(
            AGENT_NAME, "cyrup",
            "ACP-051's verify: the product, not the crate"
        );
        assert!(!AGENT_VERSION.is_empty());
    }

    /// ACP-012 — the `_meta["terminal-auth"]` probe is a STRICT `=== true`, and the typed
    /// `auth.terminal` capability is read independently of it.
    #[test]
    fn the_terminal_auth_probe_is_strict() {
        let strict = |value: serde_json::Value| {
            let mut meta = Meta::new();
            meta.insert("terminal-auth".into(), value);
            let req = InitializeRequest::new(ProtocolVersion::V1)
                .client_capabilities(ClientCapabilities::new().meta(meta));
            ClientView::from_request(&req).terminal_auth_meta
        };
        assert!(strict(serde_json::json!(true)));
        assert!(!strict(serde_json::json!(1)));
        assert!(!strict(serde_json::json!("true")));
        assert!(!strict(serde_json::json!(false)));
        assert!(!strict(serde_json::json!(null)));

        // Absent entirely.
        let bare = InitializeRequest::new(ProtocolVersion::V1);
        let view = ClientView::from_request(&bare);
        assert!(!view.terminal_auth_meta);
        assert!(!view.auth_terminal);

        // The typed 2.1.0 negotiation, which is what the `_meta` hack stood in for.
        let typed = InitializeRequest::new(ProtocolVersion::V1).client_capabilities(
            ClientCapabilities::new().auth(AuthCapabilities::new().terminal(true)),
        );
        let view = ClientView::from_request(&typed);
        assert!(view.auth_terminal);
        assert!(!view.terminal_auth_meta, "the two are independent");
    }

    /// The `OnceLock` ADR-0028 §5 prescribes instead of connection typestate: unset before
    /// `initialize`, set once after, and a second `initialize` does not widen it.
    #[test]
    fn the_client_view_is_set_once_and_never_widened() {
        let conn = AcpConnection::new(crate::sessions::null_host());
        assert!(conn.client().is_none(), "unset before initialize");

        let first = InitializeRequest::new(ProtocolVersion::V1);
        conn.record_client(ClientView::from_request(&first));
        assert_eq!(conn.client().map(|v| v.auth_terminal), Some(false));

        let second = InitializeRequest::new(ProtocolVersion::V1).client_capabilities(
            ClientCapabilities::new().auth(AuthCapabilities::new().terminal(true)),
        );
        conn.record_client(ClientView::from_request(&second));
        assert_eq!(
            conn.client().map(|v| v.auth_terminal),
            Some(false),
            "a later initialize must not widen what the agent will emit"
        );
    }
}
