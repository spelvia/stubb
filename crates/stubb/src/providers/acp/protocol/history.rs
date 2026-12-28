//! A stored conversation, collected from the updates `session/load` replays.
//!
//! ACP replays a session as the same `session/update` notifications a live
//! turn sends, without turn boundaries, ids or times: a user message starts
//! the next turn.

use agent_client_protocol::v1::schema as wire;

use super::events;
use crate::session;
use crate::turn::{self, Item, UserContent};

/// Turns collected so far.
#[derive(Debug, Default)]
pub(in crate::providers::acp) struct Replay {
    turns: Vec<turn::Turn>,
    current: Option<Current>,
}

#[derive(Debug)]
struct Current {
    mapping: events::Turn,
    items: Vec<Item>,
    user: Vec<UserContent>,
    /// The agent's id of the user message, when it reports one.
    message_id: Option<String>,
    /// The agent did something, so another user message is another turn.
    answered: bool,
}

impl Replay {
    pub(in crate::providers::acp) fn update(&mut self, update: &wire::SessionUpdate) {
        match update {
            wire::SessionUpdate::UserMessageChunk(chunk) => {
                let id = chunk.message_id.as_ref().map(|id| id.0.to_string());
                let continues = self.current.as_ref().is_some_and(|current| {
                    !current.answered
                        && (id.is_none()
                            || current.message_id.is_none()
                            || current.message_id == id)
                });
                if !continues {
                    self.end();
                }
                let current = self.current();
                if id.is_some() {
                    current.message_id = id;
                }
                add_content(&mut current.user, &chunk.content);
            }
            wire::SessionUpdate::AgentMessageChunk(_)
            | wire::SessionUpdate::AgentThoughtChunk(_)
            | wire::SessionUpdate::ToolCall(_)
            | wire::SessionUpdate::ToolCallUpdate(_)
            | wire::SessionUpdate::Plan(_) => {
                let current = self.current();
                current.answered = true;
                let events = current.mapping.update(update);
                current.collect(events);
            }
            // Settings, usage and the like are not part of the conversation.
            _ => {}
        }
    }

    pub(in crate::providers::acp) fn finish(mut self) -> Vec<turn::Turn> {
        self.end();
        self.turns
    }

    fn current(&mut self) -> &mut Current {
        let number = self.turns.len() + 1;
        self.current.get_or_insert_with(|| Current {
            mapping: events::Turn::new(format!("turn-{number}")),
            items: Vec::new(),
            user: Vec::new(),
            message_id: None,
            answered: false,
        })
    }

    fn end(&mut self) {
        let Some(mut current) = self.current.take() else {
            return;
        };
        let events = current.mapping.finish(true);
        current.collect(events);
        let id = current.mapping.id;
        let mut items = current.items;
        strip_instructions(&mut current.user);
        if !current.user.is_empty() {
            items.insert(
                0,
                Item::UserMessage {
                    id: id.clone(),
                    content: current.user,
                },
            );
        }
        if items.is_empty() {
            return;
        }
        self.turns.push(turn::Turn {
            id,
            status: turn::Status::Completed,
            items,
            started_at: None,
            completed_at: None,
            duration_ms: None,
            error: None,
        });
    }
}

impl Current {
    fn collect(&mut self, events: Vec<session::Event>) {
        for event in events {
            let session::Event::ItemEnd { mut item, .. } = event else {
                continue;
            };
            if let Item::ToolCall(call) = &mut item {
                // How long the replay took says nothing about the call.
                call.duration_ms = None;
            }
            // A plan is reported again whenever it changes.
            if let Item::Plan { id, .. } = &item
                && let Some(known) = self
                    .items
                    .iter_mut()
                    .find(|known| matches!(known, Item::Plan { id: known, .. } if known == id))
            {
                *known = item;
                continue;
            }
            self.items.push(item);
        }
    }
}

fn add_content(content: &mut Vec<UserContent>, block: &wire::ContentBlock) {
    match block {
        wire::ContentBlock::Text(new) => match content.last_mut() {
            Some(UserContent::Text { text }) => text.push_str(&new.text),
            _ => content.push(UserContent::Text {
                text: new.text.clone(),
            }),
        },
        wire::ContentBlock::Image(image) => content.push(UserContent::Image {
            source: image
                .uri
                .clone()
                .unwrap_or_else(|| "inline image".to_owned()),
        }),
        other => content.push(UserContent::Other {
            kind: serde_json::to_value(other)
                .ok()
                .and_then(|block| Some(block.get("type")?.as_str()?.to_owned()))
                .unwrap_or_else(|| "content".to_owned()),
        }),
    }
}

/// The host's instructions as a new session's first prompt carries them.
pub(in crate::providers::acp) fn instructions(text: &str) -> String {
    format!("{INSTRUCTIONS_START}{text}{INSTRUCTIONS_END}")
}

const INSTRUCTIONS_START: &str = "<system-instructions>\n";
const INSTRUCTIONS_END: &str = "\n</system-instructions>";

/// Removes [`instructions`] from a replayed user message: Stubb wrote them,
/// not the user. Agents may join them with the text that follows.
fn strip_instructions(content: &mut Vec<UserContent>) {
    let Some(UserContent::Text { text }) = content.first_mut() else {
        return;
    };
    let Some(rest) = text
        .strip_prefix(INSTRUCTIONS_START)
        .and_then(|rest| rest.split_once(INSTRUCTIONS_END))
        .map(|(_, rest)| rest.trim_start().to_owned())
    else {
        return;
    };
    if rest.is_empty() {
        content.remove(0);
    } else {
        *text = rest;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn replay(updates: Value) -> Vec<turn::Turn> {
        let mut replay = Replay::default();
        for update in updates.as_array().unwrap() {
            replay.update(&serde_json::from_value(update.clone()).unwrap());
        }
        replay.finish()
    }

    fn text(kind: &str, text: &str) -> Value {
        json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } })
    }

    #[test]
    fn a_user_message_starts_each_turn() {
        let turns = replay(json!([
            text("user_message_chunk", "<system-instructions>\nBe kind.\n</system-instructions>"),
            text("user_message_chunk", "\n\nList "),
            text("user_message_chunk", "files"),
            { "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "ls", "kind": "execute",
              "status": "completed", "rawInput": { "command": "ls" } },
            { "sessionUpdate": "plan", "entries": [] },
            { "sessionUpdate": "plan", "entries": [ { "content": "Look", "priority": "low", "status": "completed" } ] },
            text("agent_message_chunk", "One "),
            text("agent_message_chunk", "file"),
            text("user_message_chunk", "Thanks"),
        ]));
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, "turn-1");
        assert_eq!(turns[0].status, turn::Status::Completed);
        let Item::UserMessage { content, .. } = &turns[0].items[0] else {
            panic!("{:?}", turns[0].items);
        };
        assert_eq!(
            content,
            &[UserContent::Text {
                text: "List files".into()
            }]
        );
        assert!(matches!(&turns[0].items[1], Item::ToolCall(call) if call.duration_ms.is_none()));
        assert!(matches!(&turns[0].items[2], Item::Plan { text, .. } if text == "- [x] Look"));
        assert!(
            matches!(&turns[0].items[3], Item::AgentMessage { text, .. } if text == "One file")
        );
        assert_eq!(turns[0].items.len(), 4);
        assert_eq!(turns[1].id, "turn-2");
        assert_eq!(turns[1].items.len(), 1);
    }

    #[test]
    fn unanswered_messages_with_their_own_ids_are_separate_turns() {
        let message = |id: &str, text: &str| {
            json!({ "sessionUpdate": "user_message_chunk", "messageId": id,
                "content": { "type": "text", "text": text } })
        };
        let turns = replay(json!([
            message("m1", "a"),
            message("m1", "b"),
            message("m2", "c")
        ]));
        assert_eq!(turns.len(), 2);
        assert!(replay(json!([])).is_empty());
    }
}
