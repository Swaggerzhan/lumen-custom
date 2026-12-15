use std::collections::HashSet;

use super::transcript::Transcript;
use super::{feed, Message, Role};
use feed::{Page, Part, Phase};

#[derive(Default)]
pub(super) struct History {
    pub messages: Vec<Message>,
    pub transcript: Transcript,
    pub next: Option<String>,
}

pub(super) struct Snapshot {
    page: Page,
    older: bool,
    queued: HashSet<String>,
    inbox: Result<Vec<Message>, String>,
}

impl History {
    pub fn load(
        &self,
        session: String,
        older: bool,
    ) -> impl std::future::Future<Output = Result<Snapshot, String>> + Send + 'static {
        let cursor = if older { self.next.clone() } else { None };
        let mut queued = HashSet::new();
        let mut through = None;
        if !older {
            for msg in self.messages.iter().rev() {
                if msg.role == Role::Queued {
                    queued.insert(msg.id.clone());
                } else if msg.streaming.is_none() && through.is_none() {
                    through = Some(msg.id.clone());
                }
            }
        }
        async move {
            let inbox = async {
                if older {
                    Ok(Vec::new())
                } else {
                    feed::inbox(&session).await
                }
            };
            let (page, inbox) = tokio::join!(pages(&session, cursor, through), inbox);
            Ok(Snapshot {
                page: page?,
                older,
                queued,
                inbox,
            })
        }
    }

    pub fn merge(&mut self, snapshot: Snapshot) -> Result<Option<Phase>, String> {
        self.transcript.invalidate();
        let Snapshot {
            mut page,
            older,
            queued,
            inbox,
        } = snapshot;
        if older {
            let seen: HashSet<_> = self.messages.iter().map(|msg| &msg.id).collect();
            page.messages.retain(|msg| !seen.contains(&msg.id));
            self.messages.splice(0..0, page.messages);
            self.next = page.next;
            return Ok(None);
        }

        // The page is chronological. Keep the cached prefix above its first
        // overlap and any live events which arrived while the request ran.
        let ids: HashSet<_> = page.messages.iter().map(|msg| &msg.id).collect();
        let start = self
            .messages
            .iter()
            .position(|msg| ids.contains(&msg.id))
            .unwrap_or(0);
        if start == 0 {
            self.next = page.next;
        }
        let tail = self.messages.split_off(start);
        self.messages.append(&mut page.messages);
        for msg in tail {
            if let Some(existing) = self.find(&msg.id) {
                // An unfinished snapshot can contain an empty text placeholder
                // even after the observer has received deltas or the final text.
                if msg.role == Role::Assistant {
                    for (index, block) in msg.blocks.into_iter().enumerate() {
                        if index >= existing.blocks.len() {
                            existing.blocks.resize_with(index + 1, String::new);
                        }
                        if existing.blocks[index].is_empty() {
                            existing.blocks[index] = block;
                            if msg.streaming == Some(index) {
                                existing.streaming = Some(index);
                            }
                        }
                    }
                }
            } else if msg.role != Role::Queued || inbox.is_err() || !queued.contains(&msg.id) {
                self.append(msg);
            }
        }
        for msg in inbox? {
            self.append(msg);
        }
        Ok(page.phase)
    }

    fn find(&mut self, id: &str) -> Option<&mut Message> {
        self.messages.iter_mut().rev().find(|msg| msg.id == id)
    }

    pub fn append(&mut self, msg: Message) {
        if self.find(&msg.id).is_some() {
            return;
        }
        self.transcript.invalidate();
        // Replies to the current turn stay above prompts awaiting delivery.
        let mut index = self.messages.len();
        if msg.role != Role::Queued {
            while index > 0 && self.messages[index - 1].role == Role::Queued {
                index -= 1;
            }
        }
        self.messages.insert(index, msg);
    }

    pub fn delivered(&mut self, id: &str) -> bool {
        if let Some(msg) = self.find(id).filter(|m| m.role == Role::Queued) {
            msg.role = Role::User;
            self.transcript.invalidate();
            return true;
        }
        false
    }

    pub fn cancel(&mut self, id: &str) {
        self.transcript.invalidate();
        self.messages
            .retain(|msg| msg.id != id || msg.role != Role::Queued);
    }

    pub fn text(&mut self, part: &Part, text: String, complete: bool) {
        if part.ordinal > 4096 {
            return;
        }
        self.transcript.invalidate();
        if self.find(&part.message).is_none() {
            self.append(Message::new(
                part.message.clone(),
                Role::Assistant,
                Vec::new(),
            ));
        }
        let msg = self.find(&part.message).unwrap();
        if part.ordinal >= msg.blocks.len() {
            msg.blocks.resize_with(part.ordinal + 1, String::new);
        }
        let block = &mut msg.blocks[part.ordinal];
        if complete {
            *block = text;
            msg.streaming = None;
        } else if block.is_empty() || msg.streaming == Some(part.ordinal) {
            block.push_str(&text);
            msg.streaming = Some(part.ordinal);
        }
    }
}

// Reopening after a long absence can leave a gap wider than one page. Stop
// at the last cached message; scrolling up from there uses the old cursor.
async fn pages(
    session: &str,
    cursor: Option<String>,
    through: Option<String>,
) -> Result<Page, String> {
    let mut page = feed::page(session, cursor.as_deref()).await?;
    let mut cursors = HashSet::new();
    while page.messages.is_empty()
        || through
            .as_ref()
            .is_some_and(|id| !page.messages.iter().any(|m| &m.id == id))
    {
        let Some(next) = page.next.take() else { break };
        if !cursors.insert(next.clone()) {
            break;
        }
        let mut older = feed::page(session, Some(&next)).await?;
        older.messages.append(&mut page.messages);
        page.messages = older.messages;
        page.next = older.next;
    }
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, role: Role, text: &str) -> Message {
        Message::new(id.into(), role, vec![text.into()])
    }

    fn snapshot(messages: Vec<Message>, older: bool) -> Snapshot {
        Snapshot {
            page: Page {
                messages,
                ..Default::default()
            },
            older,
            queued: HashSet::new(),
            inbox: Ok(Vec::new()),
        }
    }

    #[test]
    fn overlapping_pages_keep_the_live_tail_and_the_oldest_cursor() {
        let mut history = History::default();
        let old = item("old", Role::User, "old");
        let recent = item("recent", Role::User, "recent");
        let live = item("live", Role::Assistant, "live");
        history.append(recent.clone());
        history
            .merge(snapshot(vec![old.clone(), recent.clone()], true))
            .unwrap();
        history.next = Some("older".into());
        history.append(live.clone());
        history
            .merge(snapshot(vec![recent.clone()], false))
            .unwrap();
        assert_eq!(history.messages, [old, recent, live]);
        assert_eq!(history.next.as_deref(), Some("older"));
    }

    #[test]
    fn queue_snapshot_and_late_acknowledgements_do_not_duplicate_delivery() {
        let mut history = History::default();
        let queued = item("q", Role::Queued, "next");
        history.append(queued.clone());
        let mut page = snapshot(vec![item("a", Role::Assistant, "reply")], false);
        page.inbox = Ok(vec![queued.clone()]);
        history.delivered("q");
        history.merge(page).unwrap();
        history.append(queued);
        assert_eq!(history.messages.len(), 2);
        assert_eq!(history.messages[1].role, Role::User);
        history.append(item("b", Role::Queued, "cancelled"));
        history.cancel("b");
        assert_eq!(history.messages.len(), 2);
    }

    #[test]
    fn final_block_replaces_deltas_even_when_history_arrives_late() {
        let mut history = History::default();
        let part = Part {
            message: "a".into(),
            ordinal: 1,
        };
        history.text(&part, "流".into(), false);
        history.text(&part, "式".into(), false);
        let prior = Message::new(
            "a".into(),
            Role::Assistant,
            vec!["first".into(), String::new()],
        );
        history.merge(snapshot(vec![prior.clone()], false)).unwrap();
        assert_eq!(history.messages[0].blocks, ["first", "流式"]);
        assert_eq!(history.messages[0].streaming, Some(1));
        history.text(&part, "流式正文".into(), true);
        history.merge(snapshot(vec![prior], false)).unwrap();
        assert_eq!(history.messages.len(), 1);
        assert_eq!(history.messages[0].blocks, ["first", "流式正文"]);
        assert_eq!(history.messages[0].streaming, None);
    }
}
