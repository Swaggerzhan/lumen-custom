use ratatui::{
    prelude::*,
    widgets::{Block, BorderType, Clear, Paragraph},
};

use super::{Binding, Conversation, Mode, Phase, Popup};
use crate::command::diff::{annotation::layout_input, theme};

pub(super) fn render(frame: &mut Frame, binding: &Binding, popup: &Popup, chat: &mut Conversation) {
    let screen = frame.area();
    let area = screen.inner(Margin::new(screen.width / 20, screen.height / 10));
    let ui = &theme::get().ui;
    let border = Style::new().fg(ui.border_focused);
    let muted = Style::new().fg(ui.text_secondary);
    let base = Style::new().bg(ui.bg).fg(ui.text_primary);
    let error = chat
        .submission
        .as_ref()
        .and_then(|s| s.error.as_deref())
        .or(popup.error.as_deref());
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .style(base)
        .border_style(border);
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    if inner.width < 6 || inner.height < 3 {
        return;
    }

    let width = inner.width - 4;
    // NORMAL and INSERT share the same native cursor position; only its shape changes.
    let (rows, cursor) = layout_input(
        &chat.draft,
        width.into(),
        (inner.height / 3).min(6).into(),
        true,
    );
    let input_y = inner.bottom() - rows.len() as u16;
    let history = Rect::new(inner.x + 1, inner.y, inner.width - 2, input_y - inner.y - 1);
    chat.history
        .transcript
        .render(frame, history, &chat.history.messages);
    if chat.history.messages.is_empty() {
        let label = if binding.connecting || !popup.load.is_empty() {
            "加载中…"
        } else {
            "暂无消息"
        };
        frame.render_widget(Line::styled(label, muted), history);
    }
    let separator = format!("├{}┤", "─".repeat(inner.width as usize));
    frame.render_widget(
        Line::styled(separator, border),
        Rect::new(area.x, input_y - 1, area.width, 1),
    );
    let mode = match popup.mode {
        Mode::Insert => Span::styled(" INSERT ", ui.status_added),
        Mode::Normal => Span::styled(" NORMAL ", ui.highlight),
    };
    let badge_width = mode.width() as u16;
    if inner.width > badge_width {
        frame.render_widget(
            mode.bold(),
            Rect::new(inner.right() - badge_width - 1, input_y - 1, badge_width, 1),
        );
    }
    frame.render_widget(
        Line::styled("❯", border),
        Rect::new(inner.x + 1, input_y, 1, 1),
    );
    let input = Rect::new(inner.x + 3, input_y, width, rows.len() as u16);
    frame.render_widget(Paragraph::new(rows), input);
    if let Some(cursor) = cursor {
        frame.set_cursor_position((input.x + cursor.x, input.y + cursor.y));
    }

    let unread = if chat.history.transcript.unread() {
        " ↓ 有新内容 "
    } else {
        ""
    };
    let unread = Line::styled(unread, Style::new().fg(ui.highlight).bold());
    let unread_width = unread.width().min(usize::from(inner.width)) as u16;
    let title = Line::styled(
        format!(" OpenCode · {} ", binding.session.label()),
        border.bold(),
    );
    frame.render_widget(
        title,
        Rect::new(
            inner.x + 1,
            area.y,
            inner.width.saturating_sub(unread_width + 2),
            1,
        ),
    );
    frame.render_widget(
        unread,
        Rect::new(inner.right() - unread_width, area.y, unread_width, 1),
    );

    let status = if let Some(error) = error {
        Line::styled(format!(" {error} "), Style::new().fg(ui.status_deleted))
    } else if chat.sending() {
        Line::styled(" ● Sending... ", border)
    } else {
        let progress = match (binding.active, &binding.phase) {
            (Some(false), _) => return,
            (None, _) => " … ".to_owned(),
            (_, Some(Phase::Thinking)) => " ● Thinking... ".to_owned(),
            (_, Some(Phase::Replying)) => " ● Replying... ".to_owned(),
            (_, Some(Phase::Tool { name, .. })) if !name.is_empty() => {
                format!(" ● Calling {name}... ")
            }
            _ => " ● Processing... ".to_owned(),
        };
        Line::styled(progress, border.bold())
    };
    frame.render_widget(
        status,
        Rect::new(inner.x + 1, area.bottom() - 1, inner.width - 2, 1),
    );
}
