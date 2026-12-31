//! The binary half of `cyrup_acp::AcpHost`: building a session runtime for the ACP front-end.
//!
//! `ACP-003` / `ACP-023` / `ACP-Q30`. This is the inversion the library crate cannot do for itself:
//! [`crate::session_launch::build_factory`] and [`crate::signals::spawn_abort_on_signal`] live in
//! this crate, which **depends on** `cyrup-acp`, so `cyrup-acp` defines the trait and this module
//! implements it.
//!
//! Nothing here is a port — pi-acp's counterpart is `PiRpcProcess::spawn`, which is cut outright
//! (gap-analysis 15 §3: there is no child process). What survives from that cut is the *failure
//! class*: `session/new` loses pi-acp's three ENOENT/EACCES/other spawn-diagnostic strings and
//! gains `SessionFactory::build`'s typed errors instead, which is what
//! `cyrup_acp::AcpFailure::classify` is written against.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use cyrup_acp::{
    AcpError, AcpHost, AgentSessionRuntime, BoxFuture, COMMANDS_ENV, ClientInstructions,
    CommandFilter, McpServer, Meta, RuntimeRequest, SessionsRoot,
};
use cyrup_config::AppMode;
use cyrup_mcp::config::{OAuthConfig, OAuthSetting, ServerEntry, StringRecord};
use cyrup_sdk::core::CancelToken;
use cyrup_session_svc::SessionFactory;

use crate::client_session::ClientSessionFiles;
use crate::session_launch::{HandingOn, HostMcp, McpServers};

/// Builds the factory of one session, for its directory and what the client gave it for MCP and as
/// instructions.
pub type BuildFactory = Box<
    dyn Fn(&Path, HostMcp, Option<ClientInstructions>) -> anyhow::Result<Arc<SessionFactory>>
        + Send
        + Sync,
>;

/// The client's MCP servers as cyrup's own entries.
///
/// The values are used as they are: a client sends what the server has to get, not a configuration
/// with `${VAR}` or `!command` in it. Environment variables come on top of cyrup's own.
///
/// `_meta.cyrup.requestTimeoutMs` on a server is how long one of its calls may go without an answer
/// or progress, in milliseconds. Without it that is a minute, as for any other server.
///
/// `_meta.cyrup.oauth` on an HTTP server is the client that is registered with its service, as
/// `clientId`, `clientSecret`, `scope` and `redirectUri`, and `clientName` is the name to register one
/// with. Without a `clientId`, cyrup registers one if the service lets it.
///
/// An SSE server is skipped, as `mcpCapabilities` says that cyrup has no SSE.
fn mcp_servers(servers: &[McpServer]) -> McpServers {
    let record = |pairs: Vec<(&String, &String)>| -> Option<StringRecord> {
        (!pairs.is_empty()).then(|| {
            pairs
                .into_iter()
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect()
        })
    };
    let timeout = |meta: &Option<Meta>| {
        meta.as_ref()
            .and_then(|meta| meta.get("cyrup"))
            .and_then(|cyrup| cyrup.get("requestTimeoutMs"))
            .and_then(serde_json::Value::as_f64)
    };
    let oauth = |meta: &Option<Meta>| {
        let given = meta.as_ref()?.get("cyrup")?.get("oauth")?;
        let text = |name: &str| given.get(name)?.as_str().map(str::to_owned);
        Some(OAuthSetting::Config(OAuthConfig {
            client_id: text("clientId"),
            client_secret: text("clientSecret"),
            scope: text("scope"),
            redirect_uri: text("redirectUri"),
            client_name: text("clientName"),
            ..OAuthConfig::default()
        }))
    };
    servers
        .iter()
        .filter_map(|server| match server {
            McpServer::Stdio(stdio) => Some((
                stdio.name.clone(),
                ServerEntry {
                    command: Some(stdio.command.to_string_lossy().into_owned()),
                    args: Some(stdio.args.clone()),
                    env: record(
                        stdio
                            .env
                            .iter()
                            .map(|var| (&var.name, &var.value))
                            .collect(),
                    ),
                    request_timeout_ms: timeout(&stdio.meta),
                    literal: true,
                    ..ServerEntry::default()
                },
            )),
            McpServer::Http(http) => Some((
                http.name.clone(),
                ServerEntry {
                    url: Some(http.url.clone()),
                    headers: record(
                        http.headers
                            .iter()
                            .map(|header| (&header.name, &header.value))
                            .collect(),
                    ),
                    request_timeout_ms: timeout(&http.meta),
                    oauth: oauth(&http.meta),
                    literal: true,
                    ..ServerEntry::default()
                },
            )),
            // Not the entry itself, whose headers can be secret.
            _ => {
                tracing::warn!("skipped an MCP server of a kind that cyrup does not have");
                None
            }
        })
        .collect()
}

/// The `cyrup` binary's [`AcpHost`].
///
/// Holds only what building a runtime needs: how to build a factory (which is cheap), the sessions
/// root the CLI > env > settings ladder resolved, and the cancel token the signal watcher fires.
pub struct BinaryAcpHost {
    factory: BuildFactory,
    agent_dir: PathBuf,
    /// What the subagents read of their chat, from the first session on.
    files: Mutex<Option<Arc<ClientSessionFiles>>>,
    sessions_root: SessionsRoot,
    cancel: CancelToken,
    /// What the ONE shutdown watcher tears down, re-pointed by each [`AcpHost::runtime_ready`].
    /// See [`crate::signals::RuntimeSlot`] for why this is a slot and not a captured `Arc`.
    watcher_target: crate::signals::RuntimeSlot,
    /// Whether the watcher has been armed. See [`claim_watcher`].
    watcher_armed: AtomicBool,
}

/// Claim the right to arm the shutdown watcher: `true` for exactly ONE caller, ever.
///
/// `AcpHost::runtime_ready` is called on every `session/new` and, through `build_and_install`, on
/// every `session/load` — both routine in Zed. Arming a watcher per call left N tasks each running
/// the whole of [`crate::signals::spawn_abort_on_signal_slot`]'s body on a single SIGTERM: N drains,
/// N repeat watchers, and N racing `std::process::exit(143)`. The stale watchers' runtimes are
/// already disposed (`cyrup_acp::SessionManager::install` disposes the one it replaces), so their
/// `dispose()` returns immediately and one of them can exit the process out from under the live
/// session's `session_shutdown` fanout and fsync drain.
///
/// A swap rather than a `OnceLock` because the answer is a bit, and rather than a `bool` behind the
/// existing lock because `runtime_ready` is `&self` on a `Sync` trait object and two `session/new`
/// requests can be dispatched concurrently — `swap` makes "who arms it" a single atomic decision.
fn claim_watcher(armed: &AtomicBool) -> bool {
    !armed.swap(true, Ordering::SeqCst)
}

impl BinaryAcpHost {
    /// Build the host. `main` creates no session — that is the whole point of `ACP-003`'s lazy
    /// build, and it is why its ACP arm does not call [`crate::session_launch::launch`].
    #[must_use]
    pub fn new(
        factory: BuildFactory,
        agent_dir: PathBuf,
        sessions_root: SessionsRoot,
        cancel: CancelToken,
    ) -> Self {
        Self {
            factory,
            agent_dir,
            files: Mutex::new(None),
            sessions_root,
            cancel,
            watcher_target: crate::signals::RuntimeSlot::new(),
            watcher_armed: AtomicBool::new(false),
        }
    }

    fn files(&self) -> Result<Arc<ClientSessionFiles>, AcpError> {
        let mut files = self.files.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(files) = files.as_ref() {
            return Ok(Arc::clone(files));
        }
        let new = ClientSessionFiles::new(&self.agent_dir).map_err(|error| {
            AcpError::Host(format!("cannot make a folder for the subagents: {error}"))
        })?;
        Ok(Arc::clone(files.insert(Arc::new(new))))
    }
}

impl AcpHost for BinaryAcpHost {
    fn build_runtime<'a>(
        &'a self,
        req: &'a RuntimeRequest,
    ) -> BoxFuture<'a, Result<Arc<AgentSessionRuntime>, AcpError>> {
        Box::pin(async move {
            // SEAM-033 / `ACP-003` — `create_unannounced` is pi's `createAgentSessionRuntime`, which
            // never emits `session_start`; the HOST announces. For ACP the announcement must follow
            // `initialize`, because `has_ui` and the client's advertised capabilities are what a
            // `session_start` handler should see — so the caller in `cyrup_acp::sessions` binds
            // extensions, not this function.
            //
            // `ACP-056` — the session is built AT the cwd the client named, not at the one the
            // editor happened to launch cyrup in. `create_unannounced` passes `None` and would root
            // every session in the process's own directory: the services cwd, the session directory
            // and therefore the transcript `session/list` looks for would all belong to the wrong
            // project, and a `session/list` scoped to the client's cwd would come back empty for a
            // session it had just created.
            //
            // The factory is this session's own, because the built-in extensions are made with it
            // and keep the directory, and the MCP servers, that they are made with. With one factory
            // for the connection a second project had the first one's permission policy and servers.
            cyrup_ext_subagents::read_client_agents(&req.setup.agents)
                .map_err(|error| AcpError::Setup(error.to_string()))?;
            let mcp = HostMcp {
                servers: mcp_servers(&req.setup.mcp_servers),
                opens_links: req.opens_links,
                agents: req.setup.agents.clone(),
                handing_on: Some(HandingOn {
                    files: self.files()?,
                    instructions: req.setup.instructions.clone(),
                }),
            };
            let factory = (self.factory)(req.cwd.as_path(), mcp, req.setup.instructions.clone())
                .map_err(|error| AcpError::Host(format!("{error:#}")))?;
            AgentSessionRuntime::create_unannounced_at(
                factory,
                req.target.clone(),
                Some(req.cwd.as_path().to_path_buf()),
            )
            .await
            .map_err(AcpError::Session)
        })
    }

    fn runtime_ready(&self, runtime: &Arc<AgentSessionRuntime>) {
        // Point the watcher at this runtime FIRST, so the ordering holds for both callers: the
        // arming call below finds a non-empty slot, and every later call has re-pointed the
        // already-running watcher before it returns to `SessionManager::install`.
        self.watcher_target.set(Arc::clone(runtime));

        // `ACP-023` / `ACP-006` — arm the shutdown watcher on the first runtime, exactly as the
        // `Rpc` arm does in `main`, but at the point the runtime first exists rather than before it
        // (see `AcpHost::runtime_ready`'s doc for why the startup window that leaves is empty).
        //
        // ONE watcher for the connection, not one per runtime: `runtime_ready` fires on every
        // `session/new` and every `session/load`, and a second watcher would race the first for
        // `std::process::exit` on the next SIGTERM. See [`claim_watcher`].
        //
        // The handle is deliberately dropped: `spawn_abort_on_signal_slot`'s own doc states that
        // dropping it does not stop the watcher, which lives for the run.
        if claim_watcher(&self.watcher_armed) {
            let _watcher = crate::signals::spawn_abort_on_signal_slot(
                self.watcher_target.clone(),
                self.cancel.clone(),
                AppMode::Acp,
            );
        }
    }

    fn sessions_root(&self) -> SessionsRoot {
        self.sessions_root.clone()
    }

    fn commands(&self) -> CommandFilter {
        CommandFilter::parse(std::env::var(COMMANDS_ENV).ok().as_deref())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::{claim_watcher, mcp_servers};

    /// The values go through as they are, and the time limit comes from `_meta`.
    #[test]
    fn a_clients_servers_keep_their_values() {
        let servers: Vec<cyrup_acp::McpServer> = serde_json::from_value(serde_json::json!([
            {
                "name": "files",
                "command": "/opt/files",
                "args": ["--root", "${HOME}"],
                "env": [{ "name": "TOKEN", "value": "!not-a-command" }],
                "_meta": { "cyrup": { "requestTimeoutMs": 600000 } }
            },
            {
                "type": "http",
                "name": "docs",
                "url": "https://docs.example/mcp",
                "headers": [{ "name": "X-Key", "value": "$KEY" }],
                "_meta": { "cyrup": { "oauth": {
                    "clientId": "$ID", "clientSecret": "!not-a-command", "scope": "read",
                    "redirectUri": "http://127.0.0.1:4000/back", "clientName": "An editor"
                } } }
            },
            { "type": "sse", "name": "old", "url": "https://old.example/sse", "headers": [] }
        ]))
        .unwrap();
        let entries = mcp_servers(&servers);
        assert_eq!(entries.keys().collect::<Vec<_>>(), ["files", "docs"]);

        let files = entries.get("files").unwrap();
        assert!(files.literal);
        assert_eq!(files.command.as_deref(), Some("/opt/files"));
        assert_eq!(files.args.as_deref().unwrap(), ["--root", "${HOME}"]);
        assert_eq!(files.env.as_ref().unwrap()["TOKEN"], "!not-a-command");
        assert_eq!(files.request_timeout_ms, Some(600_000.0));

        let docs = entries.get("docs").unwrap();
        assert!(docs.literal);
        assert_eq!(docs.url.as_deref(), Some("https://docs.example/mcp"));
        assert_eq!(docs.headers.as_ref().unwrap()["X-Key"], "$KEY");
        assert_eq!(docs.request_timeout_ms, None);
        assert_eq!(files.oauth, None);
        let oauth = cyrup_mcp::oauth::extract_oauth_config(docs).unwrap();
        assert_eq!(oauth.client_id.as_deref(), Some("$ID"));
        assert_eq!(oauth.client_secret.as_deref(), Some("!not-a-command"));
        assert!(oauth.literal);
        assert_eq!(oauth.scope.as_deref(), Some("read"));
        let back = oauth.redirect_uri.as_deref();
        assert_eq!(back, Some("http://127.0.0.1:4000/back"));
        assert_eq!(oauth.client_name.as_deref(), Some("An editor"));
    }

    /// One watcher per CONNECTION, not per runtime. `runtime_ready` fires on every `session/new`
    /// and every `session/load`; before this, each of those spawned a watcher of its own and one
    /// SIGTERM ran the whole teardown body N times, with N racing `std::process::exit(143)` — the
    /// stale ones returning instantly from an already-disposed `dispose()` and able to kill the
    /// process mid-`session_shutdown` fanout for the live session.
    #[test]
    fn only_the_first_runtime_arms_a_watcher() {
        let armed = AtomicBool::new(false);
        let claims = (0..8).filter(|_| claim_watcher(&armed)).count();
        assert_eq!(claims, 1, "exactly one runtime may arm the watcher");
    }

    /// Two `session/new` requests can be in flight at once — `AcpHost` is a `Sync` trait object and
    /// `cyrup_acp::connection` dispatches each off the loop — so the claim has to be atomic, not a
    /// read-then-write on a plain flag.
    #[test]
    fn concurrent_runtime_ready_calls_still_arm_exactly_one() {
        let armed = std::sync::Arc::new(AtomicBool::new(false));
        let winners: Vec<bool> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let armed = std::sync::Arc::clone(&armed);
                    scope.spawn(move || claim_watcher(&armed))
                })
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        });
        assert_eq!(winners.len(), 16, "every thread must report");
        assert_eq!(
            winners.into_iter().filter(|won| *won).count(),
            1,
            "exactly one concurrent caller may arm the watcher"
        );
    }
}
