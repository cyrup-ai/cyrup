//! Which prompts of a client are in the conversation already.
//!
//! A client that loses its connection cannot know whether its prompt arrived. It sends the prompt
//! again with the same key, and the session file says whether that key has its message, also after a
//! restart.

use cyrup_core::{Content, EntryId, Message};
use cyrup_session::agent_message::AgentMessage as Stored;
use cyrup_session::{Entry, KnownEntry};
use serde_json::{Value, json};

use super::AgentSession;
use crate::error::SessionServiceError;

/// The `custom` entry that holds a key and the entry of its message. No transcript shows it.
const PROMPT_KEY_ENTRY: &str = "cyrup-prompt-key";

/// Whether `entry` is a record of this module, which is not part of what a person reads.
pub(super) fn is_record(entry: &Entry) -> bool {
    matches!(entry, Entry::Known(KnownEntry::Custom { custom_type, .. })
        if custom_type == PROMPT_KEY_ENTRY)
}

impl AgentSession {
    /// The entry of the person's newest message with this content.
    pub async fn prompt_entry(&self, content: &[Content]) -> Option<EntryId> {
        let manager = self.manager.lock().await;
        let branch = manager.branch_path(None);
        let found = branch.iter().rev().find(|entry| {
            matches!(entry, Entry::Known(KnownEntry::Message {
                message: Stored::Core(Message::User { content: stored, .. }),
                ..
            }) if stored == content)
        });
        found.map(|entry| entry.id())
    }

    /// Remember that the prompt with this key is the message at `entry`.
    ///
    /// # Errors
    ///
    /// What writing the session file fails with.
    pub async fn remember_prompt(
        &self,
        key: &str,
        entry: &EntryId,
    ) -> Result<(), SessionServiceError> {
        let data = json!({ "key": key, "entry": entry.as_str() });
        let mut manager = self.manager.lock().await;
        manager.append_custom_entry(PROMPT_KEY_ENTRY, Some(data))?;
        Ok(())
    }

    /// Each key that [`Self::remember_prompt`] got for this conversation, with its entry.
    pub async fn remembered_prompts(&self) -> Vec<(String, EntryId)> {
        let manager = self.manager.lock().await;
        let records = manager.entries().iter().filter_map(|entry| match entry {
            Entry::Known(KnownEntry::Custom {
                data: Some(data), ..
            }) if is_record(entry) => {
                let part = |name: &str| data.get(name).and_then(Value::as_str);
                Some((part("key")?.to_string(), EntryId::from(part("entry")?)))
            }
            _ => None,
        });
        records.collect()
    }
}
