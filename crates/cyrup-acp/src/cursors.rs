//! The places in a conversation from which a client can branch it (`session/fork`).
//!
//! The protocol's name for such a place is a cursor. cyrup has one after each answer of the model that
//! waits for no tool, and its id is the id of the answer's entry in the session file, so it is the same
//! each time that the session is loaded. Only a client that asks for cursors gets them.

use agent_client_protocol::v1::schema::{
    CursorAnchor, CursorAnchorPosition, CursorCapabilities, CursorForkCapabilities, CursorId,
    CursorMessageAnchor, CursorUpdate, MessageId, SessionUpdate,
};
use cyrup_core::EntryId;
use cyrup_session_svc::CopyPoint;

/// The cursor after the answer that is `entry`, which the client knows as `message`.
#[must_use]
pub fn after(entry: &EntryId, message: MessageId) -> SessionUpdate {
    let anchor = CursorMessageAnchor::new(message, CursorAnchorPosition::After);
    let capabilities = CursorCapabilities::new().fork(CursorForkCapabilities::new());
    SessionUpdate::CursorUpdate(
        CursorUpdate::new(CursorId::new(entry.as_str()))
            .capabilities(capabilities)
            .anchor(CursorAnchor::AgentMessage(anchor)),
    )
}

/// Where `session/fork` cuts.
#[must_use]
pub fn copy_point(cursor: Option<&CursorId>) -> CopyPoint {
    match cursor {
        Some(id) => CopyPoint::Answer(EntryId::from(&*id.0)),
        None => CopyPoint::Latest,
    }
}
