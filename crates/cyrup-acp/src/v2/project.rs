//! What the rest of this crate says in protocol v1, as protocol v2 says it, and back.
//!
//! Most types are the same JSON in both versions, so they cross as JSON ([`carry`]). Written out here
//! is what differs: an edit is a Git patch, terminal output is an update of its own, whole messages
//! take the place of chunks in a replay, and a few fields have other names.

use std::path::Path;

use agent_client_protocol::v1::schema as v1;
use agent_client_protocol::v2::schema as v2;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::error::AcpFailure;

/// How long the patch of one edit may take to work out. After that it is a coarser patch.
const PATCH_TIME: std::time::Duration = std::time::Duration::from_millis(500);

/// The names of tool calls that stand for a question of an extension, and for no work.
const QUESTION_PREFIX: &str = "cyrup-ui-";

/// The same thing in the other version, for the types whose JSON is the same.
pub fn carry<T: DeserializeOwned>(from: impl Serialize) -> Option<T> {
    serde_json::to_value(from)
        .and_then(serde_json::from_value)
        .inspect_err(|error| tracing::warn!(%error, "acp: protocol v2 cannot say this"))
        .ok()
}

fn invalid(message: impl Into<String>) -> AcpFailure {
    AcpFailure::InvalidParams {
        message: message.into(),
    }
}

/// An error for a v2 client. The ways to sign in have other names in v2, and the client has them from
/// `initialize`.
pub fn error(mut error: agent_client_protocol::Error) -> agent_client_protocol::Error {
    if let Some(Value::Object(data)) = &mut error.data {
        data.remove("authMethods");
    }
    error
}

// ---- updates --------------------------------------------------------------------------------------

/// What one v1 update is in v2.
#[derive(Debug)]
pub enum Projected {
    /// A piece of a message, which needs the ID of its message.
    Piece {
        kind: Speaker,
        id: Option<v2::MessageId>,
        content: Box<v2::ContentBlock>,
    },
    Updates(Vec<v2::SessionUpdate>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speaker {
    User,
    Agent,
    Thought,
}

impl Speaker {
    pub fn chunk(self, id: v2::MessageId, content: v2::ContentBlock) -> v2::SessionUpdate {
        let chunk = v2::ContentChunk::new(content, id);
        match self {
            Self::User => v2::SessionUpdate::UserMessageChunk(chunk),
            Self::Agent => v2::SessionUpdate::AgentMessageChunk(chunk),
            Self::Thought => v2::SessionUpdate::AgentThoughtChunk(chunk),
        }
    }

    pub fn whole(self, id: v2::MessageId, content: Vec<v2::ContentBlock>) -> v2::SessionUpdate {
        match self {
            Self::User => v2::SessionUpdate::UserMessage(v2::UserMessage::new(id).content(content)),
            Self::Agent => {
                v2::SessionUpdate::AgentMessage(v2::AgentMessage::new(id).content(content))
            }
            Self::Thought => {
                v2::SessionUpdate::AgentThought(v2::AgentThought::new(id).content(content))
            }
        }
    }
}

/// A new ID for a message that no entry of the session has.
pub fn new_message_id() -> v2::MessageId {
    v2::MessageId::new(uuid::Uuid::now_v7().to_string())
}

pub fn update(update: v1::SessionUpdate) -> Projected {
    let piece = |kind, chunk: v1::ContentChunk| match carry(chunk.content) {
        Some(content) => Projected::Piece {
            kind,
            id: chunk.message_id.map(|id| v2::MessageId::new(id.0)),
            content: Box::new(content),
        },
        None => Projected::Updates(Vec::new()),
    };
    let updates = match update {
        v1::SessionUpdate::UserMessageChunk(chunk) => return piece(Speaker::User, chunk),
        v1::SessionUpdate::AgentMessageChunk(chunk) => return piece(Speaker::Agent, chunk),
        v1::SessionUpdate::AgentThoughtChunk(chunk) => return piece(Speaker::Thought, chunk),
        v1::SessionUpdate::ToolCall(call) => tool_call(&call),
        v1::SessionUpdate::ToolCallUpdate(call) => tool_call(&call),
        v1::SessionUpdate::ConfigOptionUpdate(update) => {
            let options = config_options(&update.config_options);
            vec![v2::SessionUpdate::ConfigOptionUpdate(
                v2::ConfigOptionUpdate::new(options),
            )]
        }
        v1::SessionUpdate::AvailableCommandsUpdate(update) => {
            let commands = commands(&update.available_commands);
            vec![v2::SessionUpdate::AvailableCommandsUpdate(
                v2::AvailableCommandsUpdate::new(commands),
            )]
        }
        // The effort is a config option, and the queue is not v2's: a prompt waits for its answer.
        v1::SessionUpdate::CurrentModeUpdate(_) => Vec::new(),
        v1::SessionUpdate::SessionInfoUpdate(update)
            if update.title.is_undefined() && update.updated_at.is_undefined() =>
        {
            Vec::new()
        }
        other => carry(other).into_iter().collect(),
    };
    Projected::Updates(updates)
}

/// A replay, with each message and the output of each command whole.
pub fn replay(updates: Vec<v1::SessionUpdate>) -> Vec<v2::SessionUpdate> {
    let mut out = Vec::with_capacity(updates.len());
    let mut open: Option<(Speaker, v2::MessageId, Vec<v2::ContentBlock>)> = None;
    for it in updates {
        match update(it) {
            Projected::Piece { kind, id, content } => match &mut open {
                Some((speaker, of, blocks)) if *speaker == kind && id.as_ref() == Some(of) => {
                    blocks.push(*content);
                }
                _ => {
                    let id = id.unwrap_or_else(new_message_id);
                    let before = open.replace((kind, id, vec![*content]));
                    out.extend(before.map(|(kind, id, blocks)| kind.whole(id, blocks)));
                }
            },
            Projected::Updates(updates) => {
                let before = open.take();
                out.extend(before.map(|(kind, id, blocks)| kind.whole(id, blocks)));
                out.extend(updates.into_iter().map(whole_output));
            }
        }
    }
    out.extend(open.map(|(kind, id, blocks)| kind.whole(id, blocks)));
    out
}

/// In a replay, the output of a command comes at once.
fn whole_output(update: v2::SessionUpdate) -> v2::SessionUpdate {
    match update {
        v2::SessionUpdate::TerminalOutputChunk(chunk) => v2::SessionUpdate::TerminalUpdate(
            v2::TerminalUpdate::new(chunk.terminal_id).output(v2::TerminalOutput::new(chunk.data)),
        ),
        other => other,
    }
}

/// A tool call or what changes in it: what its terminal did, and then the call itself.
fn tool_call(call: &impl Serialize) -> Vec<v2::SessionUpdate> {
    let Ok(Value::Object(mut call)) = serde_json::to_value(call) else {
        return Vec::new();
    };
    let mut out = terminal(&mut call);
    let is_empty = call.keys().all(|key| key == "toolCallId");
    if !is_empty {
        out.extend(tool_call_update(call).map(v2::SessionUpdate::ToolCallUpdate));
    }
    out
}

fn tool_call_update(mut call: Map<String, Value>) -> Option<v2::ToolCallUpdate> {
    call.retain(|_, value| !value.is_null());
    if let Some(Value::Array(content)) = call.get_mut("content") {
        for item in content {
            if item.get("type").and_then(Value::as_str) == Some("diff") {
                *item = diff(item);
            }
        }
    }
    carry(call)
}

/// Takes what v1 tells about a terminal in `_meta` out of the call.
fn terminal(call: &mut Map<String, Value>) -> Vec<v2::SessionUpdate> {
    let command = call
        .get("rawInput")
        .and_then(|input| input.get("command"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let Some(Value::Object(meta)) = call.get_mut("_meta") else {
        return Vec::new();
    };
    let id = |of: &Value| {
        let id = of.get("terminal_id").and_then(Value::as_str)?;
        Some(v2::TerminalId::new(id))
    };
    let mut out = Vec::new();
    if let Some(info) = meta.remove("terminal_info")
        && let Some(id) = id(&info)
    {
        let cwd = info.get("cwd").and_then(Value::as_str);
        let mut update = v2::TerminalUpdate::new(id);
        if let Some(command) = command {
            update = update.command(command);
        }
        if let Some(cwd) = cwd.filter(|cwd| Path::new(cwd).is_absolute()) {
            update = update.cwd(v2::AbsolutePath::new(cwd));
        }
        out.push(v2::SessionUpdate::TerminalUpdate(update));
    }
    if let Some(output) = meta.remove("terminal_output")
        && let Some(id) = id(&output)
        && let Some(data) = output.get("data").and_then(Value::as_str)
    {
        let chunk = v2::TerminalOutputChunk::new(id, BASE64.encode(data));
        out.push(v2::SessionUpdate::TerminalOutputChunk(chunk));
    }
    if let Some(exit) = meta.remove("terminal_exit")
        && let Some(id) = id(&exit)
    {
        let status =
            v2::TerminalExitStatus::new().exit_code(exit.get("exit_code").and_then(Value::as_i64));
        let update = v2::TerminalUpdate::new(id).exit_status(status);
        out.push(v2::SessionUpdate::TerminalUpdate(update));
    }
    if meta.is_empty() {
        call.remove("_meta");
    }
    out
}

/// A v1 diff, which has both texts, as the change and its Git patch.
fn diff(diff: &Value) -> Value {
    let text = |name: &str| diff.get(name).and_then(Value::as_str);
    let path = text("path").unwrap_or_default();
    let (before, after) = (text("oldText"), text("newText").unwrap_or_default());
    let operation = if before.is_some() { "modify" } else { "add" };
    let mut out = json!({
        "type": "diff",
        "changes": [{ "operation": operation, "path": path, "fileType": "text" }],
    });
    if let Some(patch) = git_patch(path, before, after)
        && let Some(out) = out.as_object_mut()
    {
        out.insert(
            "patch".to_string(),
            json!({ "format": "git_patch", "text": patch }),
        );
    }
    out
}

/// The patch from `before` to `after`, as `git diff --no-prefix` would write it for an absolute path.
fn git_patch(path: &str, before: Option<&str>, after: &str) -> Option<String> {
    if before == Some(after) {
        return None;
    }
    let name = git_name(path);
    let mut patch = format!("diff --git {name} {name}\n");
    if before.is_none() {
        patch.push_str("new file mode 100644\n");
    }
    if before.unwrap_or_default() == after {
        // An empty new file has no hunks, and Git writes no file names for it either.
        return Some(patch);
    }
    // Git ends a name that has a space with a tab, so that a reader knows where it stops.
    let end = if name.contains(' ') { "\t" } else { "" };
    let old = match before {
        Some(_) => format!("{name}{end}"),
        None => "/dev/null".to_string(),
    };
    let changes = similar::TextDiff::configure()
        .timeout(PATCH_TIME)
        .diff_lines(before.unwrap_or_default(), after);
    let hunks = changes
        .unified_diff()
        .header(&old, &format!("{name}{end}"))
        .to_string();
    patch.push_str(&hunks);
    Some(patch)
}

/// A path as Git writes it in a patch: in quotes when it has a character that would be misread.
fn git_name(path: &str) -> String {
    let is_odd = |c: char| c == '"' || c == '\\' || c.is_ascii_control();
    if !path.contains(is_odd) {
        return path.to_string();
    }
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c if c.is_ascii_control() => out.push_str(&format!("\\{:03o}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn config_options(options: &[v1::SessionConfigOption]) -> Vec<v2::SessionConfigOption> {
    let rename = |of: &mut Value, from: &str, to: &str| {
        if let Some(of) = of.as_object_mut()
            && let Some(value) = of.remove(from)
        {
            of.insert(to.to_string(), value);
        }
    };
    let options = options.iter().filter_map(|option| {
        let mut option = serde_json::to_value(option).ok()?;
        rename(&mut option, "id", "configId");
        if let Some(Value::Array(groups)) = option.get_mut("options") {
            for group in groups {
                rename(group, "group", "groupId");
            }
        }
        carry(option)
    });
    options.collect()
}

pub fn commands(commands: &[v1::AvailableCommand]) -> Vec<v2::AvailableCommand> {
    let commands = commands.iter().filter_map(|command| {
        let mut command = serde_json::to_value(command).ok()?;
        let of = command.as_object_mut()?;
        of.insert("type".to_string(), json!("command"));
        match of.get_mut("input") {
            Some(Value::Object(input)) => {
                input.insert("type".to_string(), json!("text"));
            }
            _ => drop(of.remove("input")),
        }
        carry(command)
    });
    commands.collect()
}

/// A message of the person, as the session keeps it.
pub fn blocks(content: &[cyrup_core::Content]) -> Vec<v2::ContentBlock> {
    use cyrup_core::Content;
    let blocks = content.iter().filter_map(|block| match block {
        Content::Text { text, .. } if !text.is_empty() => {
            Some(v2::ContentBlock::from(text.to_string()))
        }
        Content::Image { data, mime_type } => Some(v2::ContentBlock::Image(v2::ImageContent::new(
            data.clone(),
            mime_type.clone(),
        ))),
        _ => None,
    });
    blocks.collect()
}

// ---- questions to the person ------------------------------------------------------------------------

/// A permission request. In v2 it has a title of its own, and a question of an extension has no tool
/// call to stand for it.
pub fn permission(request: v1::RequestPermissionRequest) -> Option<v2::RequestPermissionRequest> {
    let call = request.tool_call;
    let is_question = call.tool_call_id.0.starts_with(QUESTION_PREFIX);
    let prompt = call.fields.content.iter().flatten().find_map(|content| {
        let v1::ToolCallContent::Content(content) = content else {
            return None;
        };
        match &content.content {
            v1::ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        }
    });
    let asked = prompt.or_else(|| call.fields.title.clone());
    let asked = asked.as_deref().unwrap_or_default().trim();
    let (title, more) = asked.split_once('\n').unwrap_or((asked, ""));
    let message = call
        .fields
        .raw_input
        .as_ref()
        .filter(|_| is_question && call.fields.name.is_none())
        .and_then(|input| input.get("message")?.as_str());
    let description = match (more.trim(), message) {
        ("", message) => message.map(str::to_string),
        (more, None) => Some(more.to_string()),
        (more, Some(message)) => Some(format!("{more}\n\n{message}")),
    };

    let subject = if is_question {
        None
    } else {
        let Ok(Value::Object(mut call)) = serde_json::to_value(&call) else {
            return None;
        };
        // The client has the call already. It gets the edit that the call would make, and keeps the
        // call's own title and status.
        terminal(&mut call);
        call.retain(|key, _| !matches!(key.as_str(), "title" | "status" | "_meta"));
        if let Some(Value::Array(content)) = call.get_mut("content") {
            content.retain(|item| item.get("type").and_then(Value::as_str) == Some("diff"));
            if content.is_empty() {
                call.remove("content");
            }
        }
        let call = tool_call_update(call)?;
        Some(v2::RequestPermissionSubject::ToolCall(Box::new(
            v2::ToolCallPermissionSubject::new(call),
        )))
    };
    let title = if title.is_empty() {
        "Allow this step?"
    } else {
        title
    };
    let options = carry(&request.options)?;
    let session = v2::SessionId::new(request.session_id.0);
    let mut out = v2::RequestPermissionRequest::new(session, title, options);
    out.description = description;
    out.subject = subject;
    Some(out)
}

// ---- requests of the client -------------------------------------------------------------------------

/// The parts of a request that set a session up, which three methods share.
pub struct Setup {
    pub mcp_servers: Vec<v1::McpServer>,
    pub system_prompt: Option<v1::SystemPrompt>,
    pub meta: Option<v1::Meta>,
}

impl Setup {
    pub fn read(
        servers: &[v2::McpServer],
        system_prompt: Option<&v2::SystemPrompt>,
        mut meta: Option<v2::Meta>,
    ) -> Result<Self, AcpFailure> {
        if let Some(meta) = &mut meta
            && let Some(own) = meta.remove(super::SETUP_KEY)
        {
            meta.insert("cyrup".to_owned(), own);
        }
        let mut names = std::collections::HashSet::new();
        let mcp_servers = servers
            .iter()
            .map(|server| {
                let (name, server) = mcp_server(server)?;
                if !names.insert(name.to_string()) {
                    return Err(invalid(format!("Two MCP servers are named {name}")));
                }
                Ok(server)
            })
            .collect::<Result<_, _>>()?;
        let system_prompt = match system_prompt {
            None => None,
            Some(prompt) => {
                let mode = match prompt.mode {
                    v2::SystemPromptMode::Append => "append",
                    v2::SystemPromptMode::Override => "override",
                    _ => return Err(invalid("systemPrompt.mode must be append or override")),
                };
                let text = |block: &v2::ContentBlock| match block {
                    v2::ContentBlock::Text(text) => {
                        Ok(json!({ "type": "text", "text": text.text }))
                    }
                    _ => Err(invalid("systemPrompt.content can only hold text")),
                };
                let content = prompt.content.iter().map(text);
                let content = content.collect::<Result<Vec<_>, _>>()?;
                carry(json!({ "mode": mode, "content": content }))
            }
        };
        Ok(Self {
            mcp_servers,
            system_prompt,
            meta,
        })
    }
}

fn mcp_server(server: &v2::McpServer) -> Result<(&str, v1::McpServer), AcpFailure> {
    let cannot = || invalid("An MCP server could not be read");
    Ok(match server {
        v2::McpServer::Http(http) => {
            let headers = carry(&http.headers).ok_or_else(cannot)?;
            let to = v1::McpServerHttp::new(http.name.clone(), http.url.clone())
                .headers(headers)
                .meta(http.meta.clone());
            (&http.name, v1::McpServer::Http(to))
        }
        v2::McpServer::Stdio(stdio) => {
            let command = absolute(&stdio.command, "The command of an MCP server")?;
            let env = carry(&stdio.env).ok_or_else(cannot)?;
            let to = v1::McpServerStdio::new(stdio.name.clone(), command)
                .args(stdio.args.clone())
                .env(env)
                .meta(stdio.meta.clone());
            (&stdio.name, v1::McpServer::Stdio(to))
        }
        _ => return Err(invalid("MCP servers can use stdio or http")),
    })
}

pub fn absolute(path: &v2::AbsolutePath, what: &str) -> Result<std::path::PathBuf, AcpFailure> {
    if path.0.is_absolute() {
        Ok(path.0.clone())
    } else {
        Err(invalid(format!("{what} must be an absolute path")))
    }
}

/// The blocks of a prompt. One that the agent did not say it takes is refused, and not left out.
pub fn prompt(
    prompt: &[v2::ContentBlock],
    embedded_context: bool,
) -> Result<Vec<v1::ContentBlock>, AcpFailure> {
    if prompt.is_empty() {
        return Err(invalid("prompt is empty"));
    }
    let blocks = prompt.iter().map(|block| {
        let is_taken = match block {
            v2::ContentBlock::Text(_)
            | v2::ContentBlock::ResourceLink(_)
            | v2::ContentBlock::Image(_) => true,
            v2::ContentBlock::Resource(_) => embedded_context,
            _ => false,
        };
        is_taken
            .then(|| carry(block))
            .flatten()
            .ok_or_else(|| invalid("prompt has a kind of content that cyrup does not take"))
    });
    blocks.collect()
}

pub fn option_value(
    value: &v2::SessionConfigOptionValue,
) -> Result<v1::SessionConfigOptionValue, AcpFailure> {
    Ok(match value {
        v2::SessionConfigOptionValue::Id { value } => v1::SessionConfigOptionValue::ValueId {
            value: v1::SessionConfigValueId::new(&*value.0),
        },
        v2::SessionConfigOptionValue::Boolean { value } => {
            v1::SessionConfigOptionValue::Boolean { value: *value }
        }
        _ => return Err(invalid("The value must have the type id or boolean")),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_is_what_git_would_write() {
        let changed = git_patch("/a/b.txt", Some("one\ntwo\n"), "one\n2\n").unwrap();
        assert_eq!(
            changed,
            "diff --git /a/b.txt /a/b.txt\n--- /a/b.txt\n+++ /a/b.txt\n@@ -1,2 +1,2 @@\n one\n-two\n+2\n"
        );
        let new = git_patch("/a/my file", None, "x").unwrap();
        assert_eq!(
            new,
            "diff --git /a/my file /a/my file\nnew file mode 100644\n--- /dev/null\n+++ /a/my file\t\n\
             @@ -0,0 +1 @@\n+x\n\\ No newline at end of file\n"
        );
        let empty = git_patch("/a/b", None, "").unwrap();
        assert_eq!(empty, "diff --git /a/b /a/b\nnew file mode 100644\n");
        assert_eq!(git_patch("/a/b", Some("x"), "x"), None);
    }

    #[test]
    fn a_setup_takes_what_v1_takes_and_refuses_two_servers_of_one_name() {
        let own = json!({ "compactAt": { "tokens": 1000 } });
        let meta = v2::Meta::from_iter([(super::super::SETUP_KEY.to_owned(), own.clone())]);
        let about = json!({ "requestTimeoutMs": 5 });
        let of_server = v2::Meta::from_iter([("cyrup".to_owned(), about.clone())]);
        let server = v2::McpServerHttp::new("build", "http://127.0.0.1:1/mcp").meta(of_server);
        let server = v2::McpServer::Http(server);
        let setup = Setup::read(std::slice::from_ref(&server), None, Some(meta)).unwrap();
        assert_eq!(setup.meta.unwrap()["cyrup"], own);
        let v1::McpServer::Http(kept) = &setup.mcp_servers[0] else {
            panic!("it speaks HTTP");
        };
        assert_eq!(kept.meta.as_ref().unwrap()["cyrup"], about);
        let twice = Setup::read(&[server.clone(), server], None, None);
        assert!(matches!(twice, Err(AcpFailure::InvalidParams { .. })));
    }
}
