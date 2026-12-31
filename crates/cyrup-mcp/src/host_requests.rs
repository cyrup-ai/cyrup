//! What the program that cyrup runs in can ask about MCP servers, such as an editor over ACP: how each
//! one is doing, and to sign in to one. The commands `/mcp` and `/mcp-auth` say the same to people.

use cyrup_ext::ExtError;
use cyrup_ext::native::HostCtx;
use serde_json::{Value, json};

use crate::McpExtension;
use crate::lifecycle::ConnectionStatus;
use crate::state::McpState;

/// How the servers of the session are doing. It waits until cyrup has tried to connect them.
pub const SERVERS: &str = "mcp/servers";

/// Signs in to the server `name` and connects it again. This waits for a person, for minutes if need
/// be.
pub const SIGN_IN: &str = "mcp/sign_in";

pub(crate) async fn answer(
    extension: &McpExtension,
    method: &str,
    params: &Value,
    ctx: &HostCtx,
) -> Option<Result<Value, ExtError>> {
    match method {
        SERVERS => Some(servers(extension).await),
        SIGN_IN => Some(sign_in(extension, params, ctx).await),
        _ => None,
    }
}

async fn servers(extension: &McpExtension) -> Result<Value, ExtError> {
    let state = committed(extension).await?;
    let names = state.config.mcp_servers.keys();
    let all: Vec<_> = names.map(|name| server(&state, name)).collect();
    Ok(json!({ "servers": all }))
}

async fn committed(extension: &McpExtension) -> Result<std::sync::Arc<McpState>, ExtError> {
    let state = extension.await_committed_state().await;
    state.map_err(ExtError::CommandFailed)
}

/// One server, as `/mcp status` tells it.
fn server(state: &McpState, name: &str) -> Value {
    let definition = state.config.mcp_servers.get(name);
    let is_off = definition.is_none_or(crate::config::ServerEntry::is_disabled)
        || state.blocked_project_servers.contains_key(name);
    let connection = state.manager.get_connection(name).map(|it| it.status());
    let failure = || crate::live::failure_message(state, name);
    let (status, error) = match connection {
        _ if is_off => ("disabled", None),
        Some(ConnectionStatus::Connected) => ("connected", None),
        Some(ConnectionStatus::NeedsAuth) => ("needsAuth", None),
        _ => match crate::live::failure_age_seconds(state, name) {
            Some(_) => ("failed", failure()),
            // It connects when the model uses one of its tools.
            None => ("idle", None),
        },
    };
    match error.filter(|error| !error.is_empty()) {
        Some(error) => {
            let error = crate::ui::sanitize_terminal_text(&error);
            json!({ "name": name, "status": status, "error": error })
        }
        None => json!({ "name": name, "status": status }),
    }
}

async fn sign_in(
    extension: &McpExtension,
    params: &Value,
    ctx: &HostCtx,
) -> Result<Value, ExtError> {
    let Some(name) = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return Err(ExtError::CommandFailed("name is missing".to_owned()));
    };
    let state = committed(extension).await?;
    let signed_in = extension.authenticate_server(&state, name, ctx).await;
    if !signed_in.ok {
        let message = match signed_in.message {
            message if message.is_empty() => "The sign-in was cancelled.".to_owned(),
            message => message,
        };
        return Err(ExtError::CommandFailed(message));
    }
    // What went wrong with that is in the status.
    if let Some(proxy) = extension.proxy_ctx() {
        let _ = extension.reconnect_one(&proxy, name).await;
    }
    Ok(server(&state, name))
}
