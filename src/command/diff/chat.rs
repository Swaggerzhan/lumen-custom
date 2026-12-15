mod history;
mod markdown;
mod transcript;
mod view;

use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use tokio::task::JoinSet;
use tui_textarea::{CursorMove, TextArea};

use super::opencode::{feed, Session};
use feed::{Event, Message, Part, Phase, Role};
use history::{History, Snapshot};

#[derive(Clone, Copy, Default)]
pub(super) struct Attach<'a> {
    pub session: Option<&'a Session>,
    pub active: Option<bool>,
}

// Drafts, receipts and reading positions outlive both the popup and the
// binding. Only the current binding owns a live event reader.
#[derive(Default)]
pub(super) struct Chat {
    binding: Option<Binding>,
    conversations: HashMap<String, Conversation>,
    sends: JoinSet<Receipt>,
}

struct Binding {
    session: Session,
    events: feed::Events,
    connecting: bool,
    active: Option<bool>,
    phase: Option<Phase>,
    popup: Option<Popup>,
}

#[derive(Default)]
struct Conversation {
    history: History,
    draft: TextArea<'static>,
    submission: Option<Submission>,
}

struct Submission {
    id: String,
    text: String,
    error: Option<String>,
}

struct Receipt {
    session: String,
    result: Result<(), String>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    Normal,
    #[default]
    Insert,
}

#[derive(Default)]
struct Popup {
    mode: Mode,
    streaming: Option<Part>,
    load: JoinSet<Result<Snapshot, String>>,
    refreshing: bool,
    error: Option<String>,
}

impl Chat {
    pub fn attach(&self) -> Attach<'_> {
        match &self.binding {
            Some(binding) => Attach {
                session: Some(&binding.session),
                active: binding.active,
            },
            None => Attach::default(),
        }
    }

    pub fn bind(&mut self, session: Session) {
        if let Some(binding) = &mut self.binding {
            if binding.session.id == session.id {
                binding.session = session;
                return;
            }
        }
        self.conversations.entry(session.id.clone()).or_default();
        self.binding = Some(Binding {
            events: feed::Events::subscribe(session.id.clone()),
            session,
            connecting: true,
            active: None,
            phase: None,
            popup: None,
        });
    }

    pub fn open(&mut self) -> bool {
        let Some(binding) = &mut self.binding else {
            return false;
        };
        let mut popup = Popup::default();
        if !binding.connecting {
            popup.refresh(
                &binding.session,
                &self.conversations[&binding.session.id].history,
            );
        }
        binding.popup = Some(popup);
        true
    }

    pub fn is_open(&self) -> bool {
        self.binding.as_ref().is_some_and(|b| b.popup.is_some())
    }

    pub fn inserting(&self) -> bool {
        self.binding
            .as_ref()
            .and_then(|b| b.popup.as_ref())
            .is_some_and(|p| p.mode == Mode::Insert)
    }

    pub fn tick(&mut self) {
        while let Some(receipt) = self.sends.try_join_next() {
            if let Ok(receipt) = receipt {
                let conversation = self.conversations.get_mut(&receipt.session).unwrap();
                conversation.received(receipt.result);
            }
        }
        let Some(binding) = &mut self.binding else {
            return;
        };
        let conversation = self.conversations.get_mut(&binding.session.id).unwrap();
        while let Ok(event) = binding.events.receiver.try_recv() {
            binding.apply(event, &mut conversation.history);
        }
        if let Some(popup) = &mut binding.popup {
            if let Some(result) = popup.load.try_join_next() {
                popup.refreshing = false;
                let snapshot = result
                    .map_err(|_| "OpenCode 请求已中断".to_string())
                    .and_then(|result| result)
                    .and_then(|snapshot| conversation.history.merge(snapshot));
                match snapshot {
                    Ok(phase) if binding.phase.is_none() && binding.active != Some(false) => {
                        binding.phase = phase;
                    }
                    Ok(_) => {}
                    Err(error) => popup.error = Some(error),
                }
            }
        }
    }

    pub fn render(&mut self, frame: &mut Frame) {
        let Some(binding) = &self.binding else { return };
        if let Some(popup) = &binding.popup {
            let conversation = self.conversations.get_mut(&binding.session.id).unwrap();
            view::render(frame, binding, popup, conversation);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        let Some(binding) = &mut self.binding else {
            return;
        };
        let Some(popup) = &mut binding.popup else {
            return;
        };
        let session = &binding.session;
        let conversation = self.conversations.get_mut(&session.id).unwrap();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc if popup.mode == Mode::Normal => binding.popup = None,
            KeyCode::Esc => {
                conversation.draft.cancel_selection();
                popup.mode = Mode::Normal;
            }
            KeyCode::Char(c @ ('u' | 'd')) if ctrl => {
                let history = &mut conversation.history;
                if c == 'u' && history.transcript.at_top() && history.next.is_none() {
                    return;
                }
                history.transcript.scroll(c == 'u');
                if c == 'u'
                    && history.transcript.at_top()
                    && history.next.is_some()
                    && popup.load.is_empty()
                {
                    popup.error = None;
                    popup.load.spawn(history.load(session.id.clone(), true));
                }
            }
            _ if popup.mode == Mode::Normal => {
                popup.handle_normal_key(key, &mut conversation.draft)
            }
            _ if conversation.sending() => {}
            KeyCode::Enter if key.modifiers.is_empty() => {
                let text = conversation.draft.lines().join("\n");
                if text.trim().is_empty() {
                    return;
                }
                let id = conversation
                    .submission
                    .take()
                    .filter(|previous| previous.text == text)
                    .map(|previous| previous.id)
                    .unwrap_or_else(|| format!("msg_{:032x}", rand::random::<u128>()));
                conversation.submission = Some(Submission {
                    id: id.clone(),
                    text: text.clone(),
                    error: None,
                });
                let session = session.id.clone();
                self.sends.spawn(async move {
                    let result = feed::send(&session, &id, &text).await;
                    Receipt { session, result }
                });
            }
            _ if (key.code == KeyCode::Enter && key.modifiers.contains(KeyModifiers::SHIFT))
                || (key.code == KeyCode::Char('j') && ctrl) =>
            {
                conversation.draft.insert_newline();
                conversation.submission = None;
            }
            _ => {
                if conversation.draft.input(key) {
                    conversation.submission = None;
                }
            }
        }
    }
}

impl Conversation {
    fn sending(&self) -> bool {
        self.submission.as_ref().is_some_and(|s| s.error.is_none())
    }

    fn received(&mut self, result: Result<(), String>) {
        let Some(mut submission) = self.submission.take() else {
            return;
        };
        if let Err(error) = result {
            if !self.history.messages.iter().any(|m| m.id == submission.id) {
                submission.error = Some(error);
                self.submission = Some(submission);
                return;
            }
        }
        self.history.append(Message::new(
            submission.id,
            Role::Queued,
            vec![submission.text],
        ));
        self.draft = TextArea::default();
    }
}

impl Popup {
    fn handle_normal_key(&mut self, key: KeyEvent, draft: &mut TextArea<'_>) {
        let KeyCode::Char(c) = key.code else { return };
        let command = match key.modifiers {
            KeyModifiers::NONE => c,
            KeyModifiers::SHIFT => c.to_ascii_uppercase(),
            _ => return,
        };
        let (row, col) = draft.cursor();
        let line = &draft.lines()[row];
        match command {
            'h' if col > 0 => draft.move_cursor(CursorMove::Back),
            'j' => draft.move_cursor(CursorMove::Down),
            'k' => draft.move_cursor(CursorMove::Up),
            'l' | 'a' if line.chars().nth(col).is_some() => {
                draft.move_cursor(CursorMove::Forward);
            }
            'I' => {
                let trimmed = line.trim_start();
                let indented = trimmed.len() != line.len();
                if trimmed.is_empty() {
                    draft.move_cursor(CursorMove::End);
                } else {
                    draft.move_cursor(CursorMove::Head);
                    if indented {
                        draft.move_cursor(CursorMove::WordForward);
                    }
                }
            }
            'A' => draft.move_cursor(CursorMove::End),
            _ => {}
        }
        if matches!(command, 'i' | 'a' | 'I' | 'A') {
            self.mode = Mode::Insert;
        }
    }

    fn refresh(&mut self, session: &Session, history: &History) {
        self.load = JoinSet::new();
        self.load.spawn(history.load(session.id.clone(), false));
        self.refreshing = true;
        self.error = None;
    }
}

impl Binding {
    fn apply(&mut self, event: Event, history: &mut History) {
        match event {
            Event::Connected | Event::Disconnected => {
                self.active = None;
                self.phase = None;
                if let Some(popup) = &mut self.popup {
                    popup.streaming = None;
                    if event == Event::Connected || self.connecting {
                        popup.refresh(&self.session, history);
                    }
                }
                self.connecting = false;
            }
            Event::Active(active) => {
                self.active = Some(active);
                if !active {
                    self.phase = None;
                }
            }
            Event::Renamed(title) => self.session.title = Some(title),
            Event::Thinking(true) => self.phase = Some(Phase::Thinking),
            Event::Thinking(false) => {
                if self.phase == Some(Phase::Thinking) {
                    self.phase = None;
                }
            }
            Event::Tool { id, name } => self.phase = Some(Phase::Tool { id, name }),
            Event::ToolDone(id) => {
                if matches!(&self.phase, Some(Phase::Tool { id: current, .. }) if current == &id) {
                    self.phase = None;
                }
            }
            Event::Started(part) => {
                self.phase = Some(Phase::Replying);
                if let Some(popup) = &mut self.popup {
                    popup.streaming = Some(part);
                }
            }
            Event::Delta(part, text) => {
                self.phase = Some(Phase::Replying);
                // No replay: if we missed the start or closed mid-block, a
                // suffix is not a reply. Wait for the authoritative ended text.
                if self.popup.as_ref().and_then(|p| p.streaming.as_ref()) == Some(&part) {
                    history.text(&part, text, false);
                }
            }
            Event::Ended(part, text) => {
                if self.phase == Some(Phase::Replying) {
                    self.phase = None;
                }
                if let Some(popup) = &mut self.popup {
                    popup.streaming = None;
                    history.text(&part, text, true);
                }
            }
            _ if self.popup.is_none() => {}
            Event::Enqueued(message) | Event::Notice(message) => history.append(message),
            Event::Delivered(id) => {
                if !history.delivered(&id) {
                    self.resync_inbox(history);
                }
            }
            Event::Cancelled(id) => {
                history.cancel(&id);
                self.resync_inbox(history);
            }
        }
    }

    // A prompt may leave the inbox in between the two opening snapshots.
    // Don't let a stale inbox response resurrect it or miss its delivery.
    fn resync_inbox(&mut self, history: &History) {
        if let Some(popup) = self.popup.as_mut().filter(|popup| popup.refreshing) {
            popup.refresh(&self.session, history);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_mode_resumes_on_the_current_logical_line_without_editing() {
        let lines = ["第一行", "  中文草稿", "", "尾行"];
        let mut draft = TextArea::from(lines);
        for (key, modifiers, row, col, expected) in [
            ('i', KeyModifiers::NONE, 1, 3, 3),
            ('I', KeyModifiers::SHIFT, 1, 5, 2),
            ('A', KeyModifiers::NONE, 1, 2, 6),
            ('a', KeyModifiers::NONE, 1, 6, 6),
            ('I', KeyModifiers::NONE, 2, 0, 0),
            ('A', KeyModifiers::SHIFT, 2, 0, 0),
        ] {
            let mut popup = Popup {
                mode: Mode::Normal,
                ..Popup::default()
            };
            draft.move_cursor(CursorMove::Jump(row, col));
            popup.handle_normal_key(KeyEvent::new(KeyCode::Char(key), modifiers), &mut draft);
            assert!(popup.mode == Mode::Insert);
            assert_eq!(draft.cursor(), (usize::from(row), expected));
            assert_eq!(draft.lines(), lines);
        }
    }

    #[test]
    fn normal_cursor_moves_without_editing_or_crossing_line_ends() {
        let lines = ["中文", "ab", "", "末行"];
        let mut draft = TextArea::from(lines);
        let mut popup = Popup {
            mode: Mode::Normal,
            ..Popup::default()
        };
        for (key, expected) in [
            ('l', (0, 1)),
            ('j', (1, 1)),
            ('l', (1, 2)),
            ('l', (1, 2)),
            ('k', (0, 2)),
            ('h', (0, 1)),
            ('j', (1, 1)),
            ('j', (2, 0)),
            ('h', (2, 0)),
            ('l', (2, 0)),
        ] {
            popup.handle_normal_key(
                KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE),
                &mut draft,
            );
            assert!(popup.mode == Mode::Normal);
            assert_eq!(draft.cursor(), expected);
            assert_eq!(draft.lines(), lines);
        }
    }
}
