//! The entries of an LLM conversation history.
//!
//! A session is an append-only log of [`SessionEntry`] records: finalized
//! chat [`Message`]s and the markers that change how they are read, a
//! [`SessionEntry::Compaction`] or a [`SessionEntry::Retraction`]. A module
//! keeps one in a [`SavedJournal<SessionEntry>`](crate::SavedJournal) field,
//! which is what saves it. [`build_context`] converts an entry log into the
//! message list to send to an LLM, honoring the most recent compaction;
//! [`build_history`] into the whole conversation. Neither returns a retracted
//! message.
//!
//! # Invariants
//!
//! 1. **Only finalized messages are entries.** Callers must append only
//!    messages with `streaming == false`; partial streaming emissions and
//!    their id-based dedup/replacement stay in the caller's memory.
//! 2. **No entry is updated or removed.** A compaction and a retraction are
//!    each recorded as a new entry that changes how the log is *read*.

#![cfg(feature = "llm")]

use serde::{Deserialize, Serialize};

use crate::llm::Message;

fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// One record in a session's append-only log.
///
/// Serialized as an internally tagged object (`{"type": "message", ...}`).
/// `parent_id` is reserved for future tree/fork support and is always `None`
/// for now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEntry {
    /// A finalized chat message.
    Message {
        /// Unique entry id (UUID v4).
        id: String,
        /// Reserved for future tree/fork support; always `None` for now.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// RFC3339 timestamp of when the entry was recorded.
        timestamp: String,
        /// The finalized message (`streaming == false`).
        message: Message,
    },

    /// A non-destructive compaction marker: earlier history is summarized
    /// but never removed from the store.
    Compaction {
        /// Unique entry id (UUID v4).
        id: String,
        /// Reserved for future tree/fork support; always `None` for now.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// RFC3339 timestamp of when the entry was recorded.
        timestamp: String,
        /// Summary of the history preceding `first_kept_id`.
        summary: String,
        /// Entry id of the first Message entry kept verbatim in the built
        /// context.
        first_kept_id: String,
        /// Token count of the history before compaction, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
    },

    /// A retraction marker: the messages from `first_retracted_id` up to this
    /// entry no longer count, system messages excepted. They stay in the log.
    Retraction {
        /// Unique entry id (UUID v4).
        id: String,
        /// Reserved for future tree/fork support; always `None` for now.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<String>,
        /// RFC3339 timestamp of when the entry was recorded.
        timestamp: String,
        /// Entry id of the first Message entry taken back. A marker whose
        /// entry is not in the log before it takes nothing back.
        first_retracted_id: String,
    },
}

impl SessionEntry {
    /// Creates a Message entry with a freshly generated UUID v4 id and the
    /// current time as timestamp.
    pub fn message(message: Message) -> Self {
        SessionEntry::Message {
            id: new_uuid(),
            parent_id: None,
            timestamp: now_rfc3339(),
            message,
        }
    }

    /// Creates a Compaction entry with a freshly generated UUID v4 id and
    /// the current time as timestamp.
    pub fn compaction(summary: String, first_kept_id: String, tokens_before: Option<u64>) -> Self {
        SessionEntry::Compaction {
            id: new_uuid(),
            parent_id: None,
            timestamp: now_rfc3339(),
            summary,
            first_kept_id,
            tokens_before,
        }
    }

    /// Creates a Retraction entry with a freshly generated UUID v4 id and
    /// the current time as timestamp.
    pub fn retraction(first_retracted_id: String) -> Self {
        SessionEntry::Retraction {
            id: new_uuid(),
            parent_id: None,
            timestamp: now_rfc3339(),
            first_retracted_id,
        }
    }

    /// The entry's unique id.
    pub fn id(&self) -> &str {
        match self {
            SessionEntry::Message { id, .. } => id,
            SessionEntry::Compaction { id, .. } => id,
            SessionEntry::Retraction { id, .. } => id,
        }
    }
}

/// For each entry, whether a [`SessionEntry::Retraction`] takes it back.
///
/// A system message is never taken back: one that arrived after the
/// retracted response is the prompt the next response is wanted for.
fn retracted(entries: &[SessionEntry]) -> Vec<bool> {
    let mut retracted = vec![false; entries.len()];
    for (end, entry) in entries.iter().enumerate() {
        let SessionEntry::Retraction {
            first_retracted_id, ..
        } = entry
        else {
            continue;
        };
        let Some(start) = entries[..end].iter().position(
            |e| matches!(e, SessionEntry::Message { id, .. } if id == first_retracted_id),
        ) else {
            continue;
        };
        for (flag, entry) in retracted[start..end].iter_mut().zip(&entries[start..end]) {
            *flag |=
                matches!(entry, SessionEntry::Message { message, .. } if message.role != "system");
        }
    }
    retracted
}

/// The messages of `entries` from `start` on that were not retracted, each
/// with the id of its entry.
fn live_messages(
    entries: &[SessionEntry],
    retracted: &[bool],
    start: usize,
) -> impl Iterator<Item = (Option<String>, Message)> {
    entries[start..]
        .iter()
        .zip(&retracted[start..])
        .filter(|(_, retracted)| !**retracted)
        .filter_map(|(entry, _)| match entry {
            SessionEntry::Message { id, message, .. } => Some((Some(id.clone()), message.clone())),
            _ => None,
        })
}

/// Builds the whole conversation from a session's entry log: the messages
/// of every Message entry in append order, without the retracted ones.
///
/// Compaction markers are ignored. The messages they summarize are in the
/// log as long as nothing dropped them from it.
pub fn build_history(entries: &[SessionEntry]) -> Vec<Message> {
    live_messages(entries, &retracted(entries), 0)
        .map(|(_, message)| message)
        .collect()
}

/// Builds the LLM context from a session's entry log.
///
/// With no [`SessionEntry::Compaction`] entry, returns all Message entries'
/// messages in append order.
///
/// Otherwise the *last* Compaction entry wins: the result starts with a user
/// message whose text is `"[Conversation summary]\n"` followed by the
/// compaction's `summary`, then contains every Message entry from the one
/// whose entry id equals `first_kept_id` through the end of the log. If no
/// Message entry matches `first_kept_id`, the summary message is instead
/// followed by all Message entries positioned *after* that Compaction entry.
///
/// Entries before the cut are dropped from the returned context only.
///
/// Either way, the messages a [`SessionEntry::Retraction`] takes back are
/// left out.
pub fn build_context(entries: &[SessionEntry]) -> Vec<Message> {
    build_context_with_ids(entries)
        .into_iter()
        .map(|(_, message)| message)
        .collect()
}

/// Like [`build_context`], but pairs each message with the id of the
/// [`SessionEntry`] it came from, for callers that need to map context
/// positions back to store entries. The injected summary message of a
/// compaction has no backing Message entry and carries `None`.
pub fn build_context_with_ids(entries: &[SessionEntry]) -> Vec<(Option<String>, Message)> {
    let last_compaction = entries.iter().enumerate().rev().find_map(|(i, e)| match e {
        SessionEntry::Compaction {
            summary,
            first_kept_id,
            ..
        } => Some((i, summary, first_kept_id)),
        _ => None,
    });

    let retracted = retracted(entries);
    let Some((compaction_index, summary, first_kept_id)) = last_compaction else {
        return live_messages(entries, &retracted, 0).collect();
    };

    let mut context = vec![(
        None,
        Message::user(format!("[Conversation summary]\n{summary}")),
    )];
    let start = entries
        .iter()
        .position(|e| matches!(e, SessionEntry::Message { id, .. } if id == first_kept_id))
        .unwrap_or(compaction_index + 1);
    context.extend(live_messages(entries, &retracted, start));
    context
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_entry(id: &str, text: &str) -> SessionEntry {
        SessionEntry::Message {
            id: id.to_string(),
            parent_id: None,
            timestamp: now_rfc3339(),
            message: Message::user(text.to_string()),
        }
    }

    fn compaction_entry(id: &str, summary: &str, first_kept_id: &str) -> SessionEntry {
        SessionEntry::Compaction {
            id: id.to_string(),
            parent_id: None,
            timestamp: now_rfc3339(),
            summary: summary.to_string(),
            first_kept_id: first_kept_id.to_string(),
            tokens_before: Some(1000),
        }
    }

    fn role_entry(id: &str, role: &str, text: &str) -> SessionEntry {
        let mut message = Message::user(text.to_string());
        message.role = role.to_string();
        SessionEntry::Message {
            id: id.to_string(),
            parent_id: None,
            timestamp: now_rfc3339(),
            message,
        }
    }

    fn retraction_entry(id: &str, first_retracted_id: &str) -> SessionEntry {
        SessionEntry::Retraction {
            id: id.to_string(),
            parent_id: None,
            timestamp: now_rfc3339(),
            first_retracted_id: first_retracted_id.to_string(),
        }
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages.iter().map(|m| m.text()).collect()
    }

    // build_context tests

    #[test]
    fn test_build_context_no_compaction() {
        let entries = vec![message_entry("e1", "a"), message_entry("e2", "b")];
        let context = build_context(&entries);
        assert_eq!(context.len(), 2);
        assert_eq!(context[0].text(), "a");
        assert_eq!(context[1].text(), "b");
    }

    #[test]
    fn test_build_context_with_compaction_drops_prefix() {
        let entries = vec![
            message_entry("e1", "old1"),
            message_entry("e2", "old2"),
            message_entry("e3", "kept"),
            message_entry("e4", "tail"),
            compaction_entry("c1", "the summary", "e3"),
        ];
        let context = build_context(&entries);
        assert_eq!(context.len(), 3);
        assert_eq!(context[0].role, "user");
        assert_eq!(context[0].text(), "[Conversation summary]\nthe summary");
        assert_eq!(context[1].text(), "kept");
        assert_eq!(context[2].text(), "tail");
    }

    #[test]
    fn test_build_context_last_compaction_wins() {
        let entries = vec![
            message_entry("e1", "a"),
            compaction_entry("c1", "first summary", "e1"),
            message_entry("e2", "b"),
            message_entry("e3", "c"),
            compaction_entry("c2", "second summary", "e3"),
            message_entry("e4", "d"),
        ];
        let context = build_context(&entries);
        assert_eq!(context.len(), 3);
        assert_eq!(context[0].text(), "[Conversation summary]\nsecond summary");
        assert_eq!(context[1].text(), "c");
        assert_eq!(context[2].text(), "d");
    }

    #[test]
    fn test_build_context_first_kept_id_not_found_falls_back() {
        let entries = vec![
            message_entry("e1", "old"),
            compaction_entry("c1", "the summary", "nonexistent"),
            message_entry("e2", "after1"),
            message_entry("e3", "after2"),
        ];
        let context = build_context(&entries);
        assert_eq!(context.len(), 3);
        assert_eq!(context[0].text(), "[Conversation summary]\nthe summary");
        assert_eq!(context[1].text(), "after1");
        assert_eq!(context[2].text(), "after2");
    }

    #[test]
    fn test_build_context_with_ids_pairs_entry_ids() {
        let entries = vec![
            message_entry("e1", "old"),
            message_entry("e2", "kept"),
            message_entry("e3", "tail"),
            compaction_entry("c1", "the summary", "e2"),
        ];
        let context = build_context_with_ids(&entries);
        assert_eq!(context.len(), 3);
        // The injected summary has no backing entry.
        assert_eq!(context[0].0, None);
        assert_eq!(context[0].1.text(), "[Conversation summary]\nthe summary");
        assert_eq!(context[1].0.as_deref(), Some("e2"));
        assert_eq!(context[2].0.as_deref(), Some("e3"));
    }

    // Retraction tests

    #[test]
    fn test_retraction_takes_back_up_to_the_marker() {
        let entries = vec![
            role_entry("e1", "user", "question"),
            role_entry("e2", "assistant", "call"),
            role_entry("e3", "tool", "result"),
            role_entry("e4", "assistant", "first answer"),
            retraction_entry("r1", "e2"),
            role_entry("e5", "assistant", "second answer"),
        ];
        assert_eq!(
            texts(&build_context(&entries)),
            ["question", "second answer"]
        );
        assert_eq!(
            texts(&build_history(&entries)),
            ["question", "second answer"]
        );
    }

    #[test]
    fn test_retraction_keeps_a_system_message() {
        let entries = vec![
            role_entry("e1", "user", "question"),
            role_entry("e2", "assistant", "answer"),
            role_entry("e3", "system", "new prompt"),
            retraction_entry("r1", "e2"),
        ];
        assert_eq!(texts(&build_context(&entries)), ["question", "new prompt"]);
    }

    #[test]
    fn test_retraction_of_an_absent_entry_takes_nothing_back() {
        let entries = vec![
            role_entry("e1", "user", "question"),
            role_entry("e2", "assistant", "answer"),
            retraction_entry("r1", "nonexistent"),
            // Points forward: not an entry before the marker.
            retraction_entry("r2", "e3"),
            role_entry("e3", "user", "next"),
        ];
        assert_eq!(
            texts(&build_context(&entries)),
            ["question", "answer", "next"]
        );
    }

    #[test]
    fn test_retraction_applies_behind_a_compaction() {
        let entries = vec![
            role_entry("e1", "user", "old"),
            role_entry("e2", "assistant", "old answer"),
            role_entry("e3", "user", "kept"),
            role_entry("e4", "assistant", "first answer"),
            compaction_entry("c1", "the summary", "e3"),
            retraction_entry("r1", "e4"),
            role_entry("e5", "assistant", "second answer"),
        ];
        assert_eq!(
            texts(&build_context(&entries)),
            [
                "[Conversation summary]\nthe summary",
                "kept",
                "second answer"
            ]
        );
        // The whole conversation has what the compaction summarized.
        assert_eq!(
            texts(&build_history(&entries)),
            ["old", "old answer", "kept", "second answer"]
        );
    }

    // Serde tests

    #[test]
    fn test_session_entry_retraction_serde_round_trip() {
        let entry = retraction_entry("r1", "e1");
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["type"], serde_json::json!("retraction"));
        assert_eq!(json["first_retracted_id"], serde_json::json!("e1"));
        let restored: SessionEntry = serde_json::from_value(json).unwrap();
        assert_eq!(restored, entry);
    }

    #[test]
    fn test_session_entry_message_serde_round_trip() {
        let entry = message_entry("e1", "hello");
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["type"], serde_json::json!("message"));
        // parent_id is None and must not emit a key.
        assert!(json.get("parent_id").is_none());
        let restored: SessionEntry = serde_json::from_value(json).unwrap();
        assert_eq!(restored, entry);
    }

    #[test]
    fn test_session_entry_compaction_serde_round_trip() {
        let entry = compaction_entry("c1", "summary", "e1");
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["type"], serde_json::json!("compaction"));
        assert_eq!(json["tokens_before"], serde_json::json!(1000));
        let restored: SessionEntry = serde_json::from_value(json).unwrap();
        assert_eq!(restored, entry);
    }

    #[test]
    fn test_session_entry_unknown_field_ignored() {
        let json = serde_json::json!({
            "type": "message",
            "id": "e1",
            "timestamp": "2026-07-19T00:00:00+00:00",
            "message": { "role": "user", "content": "hi" },
            "some_future_field": true,
        });
        let entry: SessionEntry = serde_json::from_value(json).unwrap();
        assert_eq!(entry.id(), "e1");
    }

    #[test]
    fn test_generated_ids_are_unique() {
        let e1 = SessionEntry::message(Message::user("a".to_string()));
        let e2 = SessionEntry::message(Message::user("a".to_string()));
        assert_ne!(e1.id(), e2.id());
    }
}
