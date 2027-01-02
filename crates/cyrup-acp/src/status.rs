//! What cyrup tells the user besides its answer: notices and context compactions.
//!
//! A retry, a queued message, an extension's `notify`, the startup inventory and an automatic
//! compaction are facts about the session, not part of what the model said. Protocol v1 has carried
//! nothing for them for most of its life, so pi-acp v0.0.33 writes each one into the conversation as
//! an `agent_message_chunk`. Current v1 has two updates of their own, `notice` and
//! `compaction_update`, each behind a client capability.
//!
//! # The fact and its spelling are apart
//!
//! [`Status`] says what happened and names no protocol type. [`Status::to_update`] is the one place
//! that spells it, for the client's [`ClientFeatures`]. A second protocol version adds a second
//! spelling here and leaves every producer alone.
//!
//! # [CYRUP-DELTA] — a client that can show a notice gets a notice
//!
//! **What differs.** pi-acp sends these as answer text to every client. Here only a client that did
//! not advertise the capability gets that text, byte for byte as before.
//!
//! **What it costs.** A notice is live only: the client may drop it, and it is not replayed by
//! `session/load`. Nothing here is the only carrier of a failure: an exhausted retry and a session
//! with no model both also fail the `session/prompt` they affect.

use agent_client_protocol::v1::schema::{
    CompactionStatus, CompactionUpdate, ContentBlock, ContentChunk, Meta, Notice, NoticeSeverity,
    SessionUpdate,
};
use serde_json::json;

use crate::turn::META_NAMESPACE;

/// Which of the optional updates this client asked for in `initialize`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientFeatures {
    /// `clientCapabilities.session.notices`.
    pub notices: bool,
    /// `clientCapabilities.session.compaction`.
    pub compaction: bool,
    /// `clientCapabilities.session.configOptions`. Such a client has the thinking level as a
    /// config option. The mode list says the same for clients from before config options, so this
    /// one does not get it: it would show the level twice.
    pub config_options: bool,
    /// `clientCapabilities._meta.terminal_output`: the client reads a command's output from the
    /// `terminal_*` `_meta`. Any other client gets it as the call's text.
    pub terminal_output: bool,
    /// `clientCapabilities.subagents`: the client shows each subagent ([`crate::subagents`]).
    pub subagents: bool,
    /// `clientCapabilities.session.cursors`: the client offers to branch a chat ([`crate::cursors`]).
    pub cursors: bool,
    /// The client gets the whole conversation from the agent: a replay has each message with its ID,
    /// its images and the thinking before it. Protocol v2 asks for that.
    pub whole_messages: bool,
}

/// How serious a [`Status::Note`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// Nothing is wrong.
    Info,
    /// Something did not go as planned, and the session goes on.
    Warning,
    /// Something failed.
    Error,
}

impl Severity {
    /// pi's exact `notifyType` strings (`types.ts:135`), which are also the protocol's.
    fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// How far a compaction has come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompactionPhase {
    /// It has begun.
    Started,
    /// It has replaced the older part of the context with this summary, if one is known.
    Completed {
        /// The summary, which the terminal interface shows too.
        summary: Option<String>,
    },
    /// It failed, and the context is as it was.
    Failed {
        /// Why.
        error: String,
    },
    /// It was stopped, and the context is as it was.
    Cancelled,
}

/// One thing to tell the user that is not part of the answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    /// A message. Its first line is a title that can stand alone.
    Note {
        /// How serious it is.
        severity: Severity,
        /// Plain text.
        text: String,
        /// Whether the text sent to a client without notices says the severity in its `_meta`, as
        /// the chunk for an extension's `notify` does (`ACP-148`).
        level_in_meta: bool,
    },
    /// A step of one compaction.
    Compaction {
        /// The same for every step of it, and for no other compaction of the session.
        id: String,
        /// Which step.
        phase: CompactionPhase,
        /// What a client without compaction updates is told, if anything.
        fallback: Option<&'static str>,
    },
}

impl Status {
    /// A [`Status::Note`] whose fallback is the bare text.
    #[must_use]
    pub fn note(severity: Severity, text: impl Into<String>) -> Self {
        Self::Note {
            severity,
            text: text.into(),
            level_in_meta: false,
        }
    }

    /// This status as a protocol v1 update for a client with `features`, or `None` when that client
    /// is told nothing.
    #[must_use]
    pub fn to_update(&self, features: ClientFeatures) -> Option<SessionUpdate> {
        match self {
            Self::Note { severity, text, .. } if features.notices => {
                let text = text.trim();
                let (title, rest) = text.split_once('\n').unwrap_or((text, ""));
                // The title is required to be non-empty, so an empty message is not a notice.
                if title.is_empty() {
                    return None;
                }
                let severity = match severity {
                    Severity::Info => NoticeSeverity::Info,
                    Severity::Warning => NoticeSeverity::Warning,
                    Severity::Error => NoticeSeverity::Error,
                };
                let rest = rest.trim();
                Some(SessionUpdate::Notice(
                    Notice::new(severity, title.trim_end())
                        .description((!rest.is_empty()).then(|| rest.to_string())),
                ))
            }
            Self::Note {
                severity,
                text,
                level_in_meta,
            } => {
                let mut chunk = ContentChunk::new(ContentBlock::from(text.clone()));
                if *level_in_meta {
                    let mut meta = Meta::new();
                    meta.insert(
                        META_NAMESPACE.to_string(),
                        json!({ "notify": { "level": severity.as_str() } }),
                    );
                    chunk = chunk.meta(meta);
                }
                Some(SessionUpdate::AgentMessageChunk(chunk))
            }
            Self::Compaction { id, phase, .. } if features.compaction => {
                let id = id.clone();
                Some(SessionUpdate::CompactionUpdate(match phase {
                    CompactionPhase::Started => {
                        CompactionUpdate::new(id, CompactionStatus::InProgress)
                    }
                    CompactionPhase::Completed { summary } => {
                        let update = CompactionUpdate::new(id, CompactionStatus::Completed);
                        match summary.as_deref().map(str::trim) {
                            Some(text) if !text.is_empty() => {
                                update.summary(vec![ContentBlock::from(text.to_string())])
                            }
                            _ => update,
                        }
                    }
                    CompactionPhase::Failed { error } => {
                        CompactionUpdate::new(id, CompactionStatus::Failed).error(error.clone())
                    }
                    CompactionPhase::Cancelled => {
                        CompactionUpdate::new(id, CompactionStatus::Cancelled)
                    }
                }))
            }
            Self::Compaction { fallback, .. } => fallback.map(|text| {
                SessionUpdate::AgentMessageChunk(ContentChunk::new(ContentBlock::from(
                    text.to_string(),
                )))
            }),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    const ALL: ClientFeatures = ClientFeatures {
        notices: true,
        compaction: true,
        config_options: false,
        terminal_output: false,
        subagents: false,
        cursors: false,
        whole_messages: false,
    };

    fn wire(status: &Status, features: ClientFeatures) -> serde_json::Value {
        serde_json::to_value(status.to_update(features)).unwrap()
    }

    /// The first line is the title and the rest is the description, and neither is in the chunk's
    /// shape any more.
    #[test]
    fn a_note_is_a_notice_for_a_client_that_shows_notices() {
        let note = Status::note(Severity::Warning, "No models available.\nUse /login.\n");
        assert_eq!(
            wire(&note, ALL),
            json!({
                "sessionUpdate": "notice", "severity": "warning",
                "title": "No models available.", "description": "Use /login."
            })
        );
        assert_eq!(
            wire(&Status::note(Severity::Info, "Retrying"), ALL),
            json!({ "sessionUpdate": "notice", "severity": "info", "title": "Retrying" })
        );
        assert_eq!(
            Status::note(Severity::Error, " \n ").to_update(ALL),
            None,
            "a notice must have a title"
        );
    }

    /// Each capability gates its own update: one alone must not switch on the other.
    #[test]
    fn without_the_capability_the_text_is_what_it_was() {
        let only_compaction = ClientFeatures {
            notices: false,
            compaction: true,
            config_options: false,
            terminal_output: false,
            subagents: false,
            cursors: false,
            whole_messages: false,
        };
        let only_notices = ClientFeatures {
            notices: true,
            compaction: false,
            config_options: false,
            terminal_output: false,
            subagents: false,
            cursors: false,
            whole_messages: false,
        };
        assert_eq!(
            wire(&Status::note(Severity::Info, "Retrying"), only_compaction),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Retrying" }
            })
        );
        let compaction = |fallback| Status::Compaction {
            id: "c1".into(),
            phase: CompactionPhase::Started,
            fallback,
        };
        assert_eq!(
            wire(&compaction(Some("Compacting")), only_notices),
            json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "Compacting" }
            })
        );
        assert_eq!(compaction(None).to_update(only_notices), None);
    }

    #[test]
    fn every_phase_of_a_compaction_has_its_status() {
        let phase = |phase| {
            wire(
                &Status::Compaction {
                    id: "c1".into(),
                    phase,
                    fallback: None,
                },
                ALL,
            )
        };
        let base = |status: &str| {
            json!({
                "sessionUpdate": "compaction_update", "compactionId": "c1", "status": status
            })
        };
        assert_eq!(phase(CompactionPhase::Started), base("in_progress"));
        assert_eq!(phase(CompactionPhase::Cancelled), base("cancelled"));
        assert_eq!(
            phase(CompactionPhase::Completed { summary: None }),
            base("completed")
        );
        let done = phase(CompactionPhase::Completed {
            summary: Some("What was done".into()),
        });
        assert_eq!(done["summary"][0]["text"], "What was done");
        let failed = phase(CompactionPhase::Failed {
            error: "too long".into(),
        });
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["error"], "too long");
    }
}
