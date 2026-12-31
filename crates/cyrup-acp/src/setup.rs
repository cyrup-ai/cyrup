//! What the client gives one session: its MCP servers, its instructions and when to compact.
//!
//! [CYRUP-DELTA] pi-acp has none of the three. The instructions are the protocol's own
//! `systemPrompt`; the compaction limit is `_meta.cyrup.compactAt`, and [`COMPACT_AT_METHOD`]
//! changes it while the session is open.

use agent_client_protocol::v1::schema::{
    ContentBlock, McpServer, Meta, SessionId, SystemPrompt, SystemPromptMode,
};
use cyrup_session_svc::CompactAt;
use serde_json::Value;

use crate::error::AcpFailure;

/// The request that says what fills the context of a session.
pub const CONTEXT_METHOD: &str = "_cyrup/session/context";

/// The request that sets when an open session is compacted.
pub const COMPACT_AT_METHOD: &str = "_cyrup/session/compact_at";

/// The requests that cyrup serves besides the protocol's own, as `agentCapabilities._meta.cyrup.methods`
/// lists them.
pub const EXTENSION_METHODS: [&str; 2] = [CONTEXT_METHOD, COMPACT_AT_METHOD];

/// What the client gives one session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionSetup {
    /// The MCP servers of this session, besides the ones cyrup is configured with.
    pub mcp_servers: Vec<McpServer>,
    /// The instructions of this session.
    pub instructions: Option<ClientInstructions>,
    /// When the session is compacted, if that is to be earlier than by cyrup's own limit.
    pub compact_at: CompactAt,
}

/// The client's instructions, and what they do to cyrup's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientInstructions {
    /// They come after cyrup's own.
    Append(String),
    /// They take the place of cyrup's own. Skills, the project's context files and the working
    /// directory are still told.
    Override(String),
}

impl SessionSetup {
    /// The setup in a request that makes or opens a session.
    ///
    /// # Errors
    ///
    /// [`AcpFailure::InvalidParams`] for instructions or a limit that cyrup cannot apply. The
    /// protocol asks for an error instead of a session that leaves them out.
    pub fn read(
        mcp_servers: &[McpServer],
        system_prompt: Option<&SystemPrompt>,
        meta: Option<&Meta>,
    ) -> Result<Self, AcpFailure> {
        let compact_at = meta
            .and_then(|meta| meta.get("cyrup"))
            .and_then(|cyrup| cyrup.get("compactAt"));
        Ok(Self {
            mcp_servers: mcp_servers.to_vec(),
            instructions: system_prompt.map(instructions).transpose()?,
            compact_at: read_compact_at(compact_at)?,
        })
    }
}

fn invalid(message: impl Into<String>) -> AcpFailure {
    AcpFailure::InvalidParams {
        message: message.into(),
    }
}

fn instructions(prompt: &SystemPrompt) -> Result<ClientInstructions, AcpFailure> {
    let blocks = prompt
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => Ok(text.text.as_str()),
            _ => Err(invalid("systemPrompt.content can only hold text")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let text = blocks.join("\n\n");
    if text.trim().is_empty() {
        return Err(invalid("systemPrompt.content is empty"));
    }
    match &prompt.mode {
        SystemPromptMode::Append => Ok(ClientInstructions::Append(text)),
        SystemPromptMode::Override => Ok(ClientInstructions::Override(text)),
        _ => Err(invalid("systemPrompt.mode must be append or override")),
    }
}

/// `{"percent": 1 to 100, "tokens": 1 or more}`, each of them optional. Nothing, or `null`, is
/// cyrup's own limit.
fn read_compact_at(value: Option<&Value>) -> Result<CompactAt, AcpFailure> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(CompactAt::default());
    };
    let limits = value
        .as_object()
        .ok_or_else(|| invalid("compactAt must be an object with percent, tokens or both"))?;
    let part = |name: &str, most: u64| match limits.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|value| (1..=most).contains(value))
            .map(Some)
            .ok_or_else(|| {
                invalid(if most == u64::MAX {
                    format!("compactAt.{name} must be a whole number of 1 or more")
                } else {
                    format!("compactAt.{name} must be a whole number from 1 to {most}")
                })
            }),
    };
    Ok(CompactAt {
        percent: part("percent", 100)?.and_then(|percent| u8::try_from(percent).ok()),
        tokens: part("tokens", u64::MAX)?,
    })
}

/// The `sessionId` of an extension request.
///
/// # Errors
///
/// [`AcpFailure::InvalidParams`] when there is none.
pub(crate) fn session_id_of(params: &Value) -> Result<SessionId, AcpFailure> {
    params
        .get("sessionId")
        .and_then(Value::as_str)
        .map(SessionId::new)
        .ok_or_else(|| invalid("sessionId is missing"))
}

/// The limit in a [`COMPACT_AT_METHOD`] request.
///
/// # Errors
///
/// As [`SessionSetup::read`].
pub(crate) fn compact_at_of(params: &Value) -> Result<CompactAt, AcpFailure> {
    read_compact_at(params.get("compactAt"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read(prompt: Value, meta: Value) -> Result<SessionSetup, AcpFailure> {
        let prompt: Option<SystemPrompt> = serde_json::from_value(prompt).unwrap();
        let meta: Option<Meta> = serde_json::from_value(meta).unwrap();
        SessionSetup::read(&[], prompt.as_ref(), meta.as_ref())
    }

    #[test]
    fn a_request_that_says_nothing_changes_nothing() {
        assert_eq!(
            read(Value::Null, Value::Null).unwrap(),
            SessionSetup::default()
        );
        assert_eq!(
            read(Value::Null, json!({"cyrup": {"compactAt": null}})).unwrap(),
            SessionSetup::default()
        );
    }

    #[test]
    fn instructions_are_read_in_both_modes() {
        let text = json!([{"type": "text", "text": "one"}, {"type": "text", "text": "two"}]);
        assert_eq!(
            read(json!({"mode": "append", "content": text}), Value::Null)
                .unwrap()
                .instructions,
            Some(ClientInstructions::Append("one\n\ntwo".into()))
        );
        assert_eq!(
            read(json!({"mode": "override", "content": text}), Value::Null)
                .unwrap()
                .instructions,
            Some(ClientInstructions::Override("one\n\ntwo".into()))
        );
    }

    #[test]
    fn instructions_that_cannot_be_applied_are_refused() {
        let link = json!([{"type": "resource_link", "name": "a", "uri": "file:///a"}]);
        for prompt in [
            json!({"mode": "_mine", "content": [{"type": "text", "text": "one"}]}),
            json!({"mode": "append", "content": link}),
            json!({"mode": "append", "content": []}),
            json!({"mode": "override", "content": [{"type": "text", "text": " \n"}]}),
        ] {
            assert!(
                matches!(
                    read(prompt.clone(), Value::Null),
                    Err(AcpFailure::InvalidParams { .. })
                ),
                "{prompt}"
            );
        }
    }

    #[test]
    fn a_limit_is_read_and_a_wrong_one_refused() {
        let limit = |at: Value| read(Value::Null, json!({"cyrup": {"compactAt": at}}));
        assert_eq!(
            limit(json!({"percent": 80, "tokens": 225_000}))
                .unwrap()
                .compact_at,
            CompactAt {
                percent: Some(80),
                tokens: Some(225_000)
            }
        );
        for wrong in [
            json!(80),
            json!({"percent": 0}),
            json!({"percent": 101}),
            json!({"percent": 0.8}),
            json!({"tokens": 0}),
            json!({"tokens": "many"}),
        ] {
            assert!(limit(wrong.clone()).is_err(), "{wrong}");
        }
    }
}
