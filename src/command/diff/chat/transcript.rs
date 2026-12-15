use std::collections::HashMap;

use ratatui::{
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    Frame,
};
use unicode_width::UnicodeWidthStr;

use super::markdown::{self, Row};
use super::{Message, Role};
use crate::command::diff::theme;

#[derive(Default)]
pub(super) struct Transcript {
    cache: HashMap<String, CachedMessage>,
    entries: Vec<Entry>,
    anchor: Option<Anchor>,
    offset: usize,
    width: u16,
    height: usize,
    total: usize,
    unread: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Anchor {
    id: String,
    line: usize,
}

struct Entry {
    id: String,
    start: usize,
    height: usize,
}

struct CachedMessage {
    role: Role,
    width: u16,
    label: Vec<Line<'static>>,
    blocks: Vec<CachedBlock>,
    height: usize,
}

#[derive(Default)]
struct CachedBlock {
    source: String,
    markdown: bool,
    parsed: Vec<Row>,
    wrapped: Vec<Line<'static>>,
    width: u16,
}

impl Transcript {
    pub(super) fn invalidate(&mut self) {
        self.width = 0;
    }

    pub(super) fn render(&mut self, frame: &mut Frame, area: Rect, messages: &[Message]) {
        if area.is_empty() {
            return;
        }
        let ui = &theme::get().ui;
        let inset = if area.width >= 5 { 2 } else { 0 };
        let width = area.width - inset - u16::from(inset > 0);
        if self.width != width || self.height != usize::from(area.height) {
            self.update(messages, width, area.height);
        }
        let first = self
            .entries
            .partition_point(|entry| entry.start + entry.height <= self.offset);
        let end = self.offset.saturating_add(self.height).min(self.total);
        for entry in self.entries[first..]
            .iter()
            .take_while(|entry| entry.start < end)
        {
            let message = &self.cache[&entry.id];
            // The inter-message gap stays on the base background. Paint the
            // rail on every visible user row, even with the label off-screen.
            for row in self.offset.max(entry.start)..end.min(entry.start + message.height) {
                let y = area.y + (row - self.offset) as u16;
                if matches!(message.role, Role::User | Role::Queued) && inset > 0 {
                    let strip = Rect::new(area.x, y, area.width, 1);
                    frame
                        .buffer_mut()
                        .set_style(strip, Style::new().bg(ui.footer_branch_bg));
                    frame.render_widget(Span::styled("▐", ui.highlight), strip);
                }
                if let Some(line) = message.line(row - entry.start) {
                    frame.render_widget(line, Rect::new(area.x + inset, y, width, 1));
                }
            }
        }
    }

    pub(super) fn scroll(&mut self, up: bool) {
        if self.height == 0 {
            return;
        }
        let step = (self.height / 2).max(1);
        let offset = if up {
            self.offset.saturating_sub(step)
        } else {
            self.offset.saturating_add(step).min(self.bottom())
        };
        self.set_offset(offset, !up && offset == self.bottom());
    }

    pub(super) fn at_top(&self) -> bool {
        self.offset == 0 || self.total <= self.height
    }

    pub(super) fn unread(&self) -> bool {
        self.unread
    }

    fn update(&mut self, messages: &[Message], width: u16, height: u16) {
        let anchor_index = self
            .anchor
            .as_ref()
            .and_then(|anchor| messages.iter().position(|message| message.id == anchor.id));
        let order_changed = self.entries.len() != messages.len()
            || self
                .entries
                .iter()
                .zip(messages)
                .any(|(entry, message)| entry.id != message.id);
        let mut layout_changed = order_changed;
        for (index, message) in messages.iter().enumerate() {
            if !self.cache.contains_key(&message.id) {
                self.cache
                    .insert(message.id.clone(), CachedMessage::new(message.role));
            }
            let cached = self.cache.get_mut(&message.id).unwrap();
            let old_height = cached.height;
            let changed = cached.update(message, width);
            layout_changed |= old_height != cached.height;
            if changed && cached.height > 0 && anchor_index.is_some_and(|anchor| index >= anchor) {
                self.unread = true;
            }
        }
        if order_changed {
            self.entries = messages
                .iter()
                .map(|message| Entry {
                    id: message.id.clone(),
                    start: 0,
                    height: 0,
                })
                .collect();
            let ids: std::collections::HashSet<_> =
                messages.iter().map(|message| message.id.as_str()).collect();
            self.cache.retain(|id, _| ids.contains(id.as_str()));
        }
        if layout_changed {
            self.total = 0;
            for entry in &mut self.entries {
                let height = self.cache[&entry.id].height;
                entry.start = self.total;
                entry.height = if height == 0 { 0 } else { height + 1 };
                self.total += entry.height;
            }
            self.total = self.total.saturating_sub(1);
        }
        self.width = width;
        self.height = usize::from(height);
        // Reflow or loading a short previous page may leave space below a pinned row.
        let following = self.anchor.is_none();
        let offset = match &self.anchor {
            Some(anchor) => self
                .entries
                .iter()
                .find(|entry| entry.id == anchor.id && entry.height > 0)
                .map(|entry| entry.start + anchor.line.min(entry.height - 1))
                .unwrap_or(self.offset)
                .min(self.total.saturating_sub(1)),
            None => self.bottom(),
        };
        self.set_offset(offset, following);
    }

    fn bottom(&self) -> usize {
        self.total.saturating_sub(self.height)
    }

    fn set_offset(&mut self, offset: usize, following: bool) {
        self.offset = offset;
        self.anchor = if following {
            None
        } else {
            self.entries
                .iter()
                .find(|entry| entry.height > 0 && entry.start + entry.height > offset)
                .map(|entry| Anchor {
                    id: entry.id.clone(),
                    line: offset - entry.start,
                })
        };
        if self.anchor.is_none() {
            self.unread = false;
        }
    }
}

impl CachedMessage {
    fn new(role: Role) -> Self {
        Self {
            role,
            width: 0,
            label: Vec::new(),
            blocks: Vec::new(),
            height: 0,
        }
    }

    fn update(&mut self, message: &Message, width: u16) -> bool {
        let mut changed = self
            .blocks
            .iter()
            .skip(message.blocks.len())
            .any(|block| !block.source.is_empty());
        self.blocks
            .resize_with(message.blocks.len(), CachedBlock::default);
        for (index, (block, source)) in self.blocks.iter_mut().zip(&message.blocks).enumerate() {
            changed |= block.update(
                source,
                message.role == Role::Assistant && message.streaming != Some(index),
                width,
            );
        }
        if self.width != width
            || self.role != message.role
            || self.label.is_empty()
            || (message.role == Role::Notice && changed)
        {
            let ui = &theme::get().ui;
            self.label = if message.role == Role::Notice {
                let text = message
                    .blocks
                    .iter()
                    .filter(|block| !block.is_empty())
                    .map(|block| sanitize(block).replace(['\n', '\t'], " "))
                    .collect::<Vec<_>>()
                    .join(" ");
                if text.is_empty() {
                    Vec::new()
                } else {
                    vec![Line::styled(text, Style::default().fg(ui.status_deleted))]
                }
            } else {
                let (label, color) = match message.role {
                    Role::User => ("User", ui.highlight),
                    Role::Queued => ("User · Queued", ui.highlight),
                    Role::Assistant => ("OpenCode", ui.border_focused),
                    Role::Notice => unreachable!(),
                };
                wrap(
                    &[Line::styled(
                        label,
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    )],
                    width,
                )
            };
            if message.role == Role::Assistant {
                self.label.push(Line::default());
            }
        }
        self.width = width;
        self.role = message.role;
        let count = self
            .blocks
            .iter()
            .filter(|block| !block.wrapped.is_empty())
            .count();
        self.height = if message.role == Role::Notice {
            self.label.len()
        } else if count == 0 {
            0
        } else {
            self.label.len()
                + self
                    .blocks
                    .iter()
                    .map(|block| block.wrapped.len())
                    .sum::<usize>()
                + count
                - 1
        };
        changed
    }

    fn line(&self, mut row: usize) -> Option<&Line<'static>> {
        if row < self.label.len() {
            return self.label.get(row);
        }
        if self.role == Role::Notice {
            return None;
        }
        row -= self.label.len();
        for block in self.blocks.iter().filter(|block| !block.wrapped.is_empty()) {
            if row < block.wrapped.len() {
                return block.wrapped.get(row);
            }
            row -= block.wrapped.len();
            if row == 0 {
                return None;
            }
            row -= 1;
        }
        None
    }
}

impl CachedBlock {
    fn update(&mut self, source: &str, markdown: bool, width: u16) -> bool {
        let changed = self.source != source;
        let reparse = changed || self.markdown != markdown;
        if reparse {
            let text = sanitize(source);
            self.parsed = if text.is_empty() {
                Vec::new()
            } else if markdown {
                markdown::parse(&text)
            } else {
                plain_lines(&text).into_iter().map(Row::Text).collect()
            };
            if changed {
                self.source.clear();
                self.source.push_str(source);
            }
            self.markdown = markdown;
        }
        if reparse || self.width != width {
            self.wrapped = wrap_rows(&self.parsed, width);
            self.width = width;
        }
        changed
    }
}

fn plain_lines(text: &str) -> Vec<Line<'static>> {
    text.split('\n')
        .map(|line| Line::from(line.to_owned()))
        .collect()
}

fn wrap_rows(rows: &[Row], width: u16) -> Vec<Line<'static>> {
    let t = theme::get();
    let edge = Style::new().fg(t.ui.text_muted);
    let mut result = Vec::new();
    for row in rows {
        match row {
            Row::Quote(line) if width > 3 => {
                for mut row in wrap(std::slice::from_ref(line), width - 2) {
                    row.spans.insert(0, Span::styled("│ ", t.ui.border_focused));
                    row.style = Style::new().fg(t.ui.text_secondary);
                    result.push(row);
                }
            }
            Row::Text(line) | Row::Quote(line) => {
                result.extend(wrap(std::slice::from_ref(line), width));
            }
            Row::Rule => result.push(Line::styled("─".repeat(width as usize), edge)),
            Row::Code { lines, .. } if width < 6 => result.extend(wrap(lines, width)),
            Row::Code { language, lines } => {
                let inner = usize::from(width - 2);
                let mut top = Line::from(Span::styled("┌─", edge));
                if !language.is_empty() && language.width() + 3 <= inner {
                    top.push_span(Span::styled(format!(" {language} "), t.ui.border_focused));
                }
                top.push_span(Span::styled(
                    format!("{}┐", "─".repeat(inner + 1 - top.width())),
                    edge,
                ));
                result.push(top);
                for mut row in wrap(lines, width - 4) {
                    let padding = inner.saturating_sub(1 + row.width());
                    row.style = Style::new().bg(t.diff.context_bg).fg(t.syntax.default_text);
                    row.spans.insert(0, Span::styled("│ ", edge));
                    row.push_span(Span::styled(format!("{}│", " ".repeat(padding)), edge));
                    result.push(row);
                }
                result.push(Line::styled(format!("└{}┘", "─".repeat(inner)), edge));
            }
        }
    }
    result
}

fn wrap(lines: &[Line<'_>], width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width);
    if width == 0 {
        return Vec::new();
    }
    let mut result = Vec::new();
    for line in lines {
        let mut row = Line::default();
        let mut used = 0;
        let mut column = 0;
        // Markdown spans can split graphemes and decode entities into controls.
        let text = Span::raw(line.to_string());
        let mut ranges = line
            .spans
            .iter()
            .scan(0, |end, span| {
                *end += span.content.len();
                Some((*end, span.style))
            })
            .peekable();
        let mut byte = 0;
        for grapheme in text.styled_graphemes(Style::default()) {
            while ranges.peek().is_some_and(|(end, _)| *end <= byte) {
                ranges.next();
            }
            let style = line
                .style
                .patch(ranges.peek().map(|(_, style)| *style).unwrap_or_default());
            byte += grapheme.symbol.len();
            if grapheme.symbol != "\t" && grapheme.symbol.chars().any(char::is_control) {
                continue;
            }
            let spaces = 4 - column % 4;
            let (symbol, cells, repeat) = if grapheme.symbol == "\t" {
                (" ", 1, spaces)
            } else {
                let cells = UnicodeWidthStr::width(grapheme.symbol);
                if cells > width {
                    ("�", 1, 1)
                } else {
                    (grapheme.symbol, cells, 1)
                }
            };
            for _ in 0..repeat {
                if used + cells > width {
                    result.push(std::mem::take(&mut row));
                    used = 0;
                }
                match row.spans.last_mut() {
                    Some(span) if span.style == style => {
                        span.content.to_mut().push_str(symbol);
                    }
                    _ => row.spans.push(Span::styled(symbol.to_owned(), style)),
                }
                used += cells;
                column += cells;
            }
        }
        result.push(row);
    }
    result
}

fn sanitize(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        let control = if c == '\x1b' { chars.next() } else { Some(c) };
        match control {
            Some('[' | '\u{9b}') if c == '\x1b' || c == '\u{9b}' => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            Some(
                ']' | 'P' | '^' | '_' | 'X' | '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}',
            ) if c == '\x1b' || c.is_control() => {
                while let Some(c) = chars.next() {
                    if c == '\x07' || c == '\u{9c}' || (c == '\x1b' && chars.peek() == Some(&'\\'))
                    {
                        if c == '\x1b' {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            _ if c == '\x1b' => {}
            Some('\r') => {
                if chars.peek() != Some(&'\n') {
                    result.push('\n');
                }
            }
            Some('\n' | '\t') => result.push(c),
            Some(c) if !c.is_control() => result.push(c),
            _ => {}
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use ratatui::{backend::TestBackend, Terminal};

    use super::*;

    fn message(id: &str, role: Role, blocks: &[&str]) -> Message {
        Message {
            id: id.to_owned(),
            role,
            blocks: blocks.iter().map(|block| (*block).to_owned()).collect(),
            streaming: None,
        }
    }

    fn history(count: usize) -> Vec<Message> {
        (0..count)
            .map(|index| message(&index.to_string(), Role::User, &[&format!("body {index}")]))
            .collect()
    }

    fn strings(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn roles_blocks_and_notice() {
        let mut transcript = Transcript::default();
        let messages = vec![
            message("u", Role::User, &["", "**原文**\n  缩进", "", "第二块"]),
            message("q", Role::Queued, &["排队"]),
            message("a", Role::Assistant, &["**粗体**"]),
            message("n", Role::Notice, &["失败\n请重试", "原因"]),
            message("empty", Role::Assistant, &[""]),
        ];
        transcript.update(&messages, 40, 40);
        let user = &transcript.cache["u"];
        assert_eq!(
            (0..user.height)
                .map(|row| user.line(row).map(ToString::to_string).unwrap_or_default())
                .collect::<Vec<_>>(),
            ["User", "**原文**", "  缩进", "", "第二块"]
        );
        assert_eq!(strings(&transcript.cache["q"].label), ["User · Queued"]);
        assert_eq!(strings(&transcript.cache["a"].label), ["OpenCode", ""]);
        assert_eq!(strings(&transcript.cache["a"].blocks[0].wrapped), ["粗体"]);
        assert_eq!(strings(&transcript.cache["n"].label), ["失败 请重试 原因"]);
        assert_eq!(transcript.cache["n"].height, 1);
        assert_eq!(transcript.cache["empty"].height, 0);
        assert!(transcript.at_top());
    }

    #[test]
    fn markdown_formats_prose_and_frames_highlighted_code_without_fences() {
        let text = "## 标题\n\n**粗体** 和 `行内代码`\n\n> 引用\n\n- 列表\n\n```rust\n    let 中文 = 1;\n```\n\n\
                    | 列 | 值 |\n| --- | --- |\n| A | **原文** |\n\n**结尾**";
        let lines = wrap_rows(&markdown::parse(text), 40);
        let plain = strings(&lines);
        assert_eq!(plain[0], "标题");
        assert!(plain.contains(&"粗体 和 行内代码".to_owned()));
        assert!(plain.contains(&"│ 引用".to_owned()));
        assert!(plain.contains(&"• 列表".to_owned()));
        assert!(plain.iter().any(|line| line.starts_with("┌─ rust ")));
        let code = lines
            .iter()
            .find(|line| line.to_string().starts_with("│     let 中文"))
            .unwrap();
        assert_eq!(code.width(), 40);
        assert_eq!(code.style.bg, Some(theme::get().diff.context_bg));
        assert!(code.spans.iter().any(|s| {
            s.style.fg == Some(theme::get().syntax.keyword) && s.content.contains("let")
        }));
        assert!(plain.contains(&"| A | **原文** |".to_owned()));
        assert_eq!(plain.last().unwrap(), "结尾");
        assert!(lines.iter().flat_map(|line| &line.spans).any(|span| {
            span.style.add_modifier.contains(Modifier::BOLD) && span.content == "粗体"
        }));
        assert!(!plain.iter().any(|line| line.contains("```")));
    }

    #[test]
    fn code_wraps_inside_the_box_and_keeps_literal_markdown() {
        let parsed = markdown::parse("```unknown\n**中文**\n\n| --- | --- |\n```");
        for width in 1..25 {
            let rows = wrap_rows(&parsed, width);
            assert!(rows.iter().all(|row| row.width() <= width as usize));
            if width >= 6 {
                assert!(rows.iter().all(|row| row.width() == width as usize));
            }
        }
        let lines = strings(&wrap_rows(&parsed, 20));
        assert!(lines[1].contains("**中文**"));
        assert_eq!(lines[2], "│                  │");
        assert!(lines[3].contains("| --- | --- |"));
    }

    #[test]
    fn user_rail_and_background_cover_wrapped_rows_but_not_the_gap_or_reply() {
        let mut transcript = Transcript::default();
        let messages = [
            message("u", Role::User, &["一二三四五六七八九十"]),
            message("a", Role::Assistant, &["回复"]),
        ];
        let mut terminal = Terminal::new(TestBackend::new(14, 6)).unwrap();
        let frame = terminal
            .draw(|frame| {
                let area = frame.area();
                transcript.render(frame, area, &messages);
            })
            .unwrap();
        // The user label scrolled out. Both remaining lines still identify the speaker.
        for y in 0..2 {
            assert_eq!(frame.buffer[(0, y)].symbol(), "▐");
            assert_eq!(frame.buffer[(13, y)].bg, theme::get().ui.footer_branch_bg);
        }
        for y in 2..6 {
            assert_ne!(frame.buffer[(0, y)].symbol(), "▐");
            assert_ne!(frame.buffer[(13, y)].bg, theme::get().ui.footer_branch_bg);
        }
        assert_eq!(frame.buffer[(2, 3)].symbol(), "O");
        assert_eq!(frame.buffer[(2, 5)].symbol(), "回");
    }

    #[test]
    fn wraps_graphemes_without_trimming_indentation() {
        let lines = wrap(&plain_lines("  中a\u{301}👩‍💻文\n\t尾  "), 4);
        assert_eq!(
            strings(&lines),
            ["  中", "a\u{301}👩‍💻", "文", "    ", "尾  "]
        );
        assert!(lines.iter().all(|line| line.width() <= 4));
        assert_eq!(strings(&wrap(&plain_lines("中文"), 1)), ["�", "�"]);
        assert!(wrap(&plain_lines("字"), 0).is_empty());
        let split = Line::from(vec![
            Span::raw("👩"),
            Span::styled("\u{200d}", Style::default().add_modifier(Modifier::BOLD)),
            Span::raw("💻中"),
        ]);
        assert_eq!(strings(&wrap(&[split], 4)), ["👩‍💻中"]);
    }

    #[test]
    fn strips_terminal_sequences_and_normalizes_newlines() {
        let text = "a\x1b[31m红\x1b[0m\x1b]0;title\x07b\x1bPpayload\x1b\\\
                    \u{9b}2Jc\x07\r\n\t尾\r行";
        assert_eq!(sanitize(text), "a红bc\n\t尾\n行");
        let rows = wrap(&plain_lines(&sanitize(text)), 80);
        assert!(strings(&rows)
            .iter()
            .all(|row| !row.chars().any(char::is_control)));
        let decoded = wrap_rows(&markdown::parse("&#27;[31m&#x9b;2J正文"), 80);
        assert!(strings(&decoded)
            .iter()
            .all(|row| !row.chars().any(char::is_control)));
    }

    #[test]
    fn reuses_unchanged_blocks_and_markdown_across_widths() {
        let mut cached = CachedMessage::new(Role::Assistant);
        let mut msg = message("a", Role::Assistant, &["**已完成**", "**正在生成"]);
        msg.streaming = Some(1);
        cached.update(&msg, 40);
        let parsed = cached.blocks[0].parsed.as_ptr();
        let wrapped = cached.blocks[0].wrapped.as_ptr();
        cached.update(&msg, 40);
        assert_eq!(cached.blocks[0].parsed.as_ptr(), parsed);
        assert_eq!(cached.blocks[0].wrapped.as_ptr(), wrapped);
        msg.blocks[1].push_str("**");
        cached.update(&msg, 40);
        assert_eq!(cached.blocks[0].wrapped.as_ptr(), wrapped);
        assert_eq!(strings(&cached.blocks[1].wrapped), ["**正在生成**"]);
        msg.streaming = None;
        assert!(!cached.update(&msg, 40));
        assert_eq!(strings(&cached.blocks[1].wrapped), ["正在生成"]);
        cached.update(&msg, 20);
        assert_eq!(cached.blocks[0].parsed.as_ptr(), parsed);
    }

    #[test]
    fn half_pages_follow_bottom_and_include_short_history_at_top() {
        let mut transcript = Transcript::default();
        let mut messages = history(10);
        transcript.update(&messages, 40, 6);
        assert_eq!(transcript.offset, transcript.bottom());
        let bottom = transcript.offset;
        transcript.scroll(true);
        assert_eq!(transcript.offset, bottom - 3);
        assert!(!transcript.at_top());
        messages.push(message("new", Role::Assistant, &["新内容"]));
        transcript.update(&messages, 40, 6);
        assert!(transcript.unread());
        for _ in 0..20 {
            transcript.scroll(false);
        }
        assert!(transcript.anchor.is_none());
        assert!(!transcript.unread());
        for _ in 0..20 {
            transcript.scroll(true);
        }
        assert!(transcript.at_top());
        let mut short = Transcript::default();
        short.update(&messages[..1], 40, 6);
        assert!(short.anchor.is_none());
        short.scroll(true);
        assert!(short.at_top());
        assert!(short.anchor.is_some());
        let old = message("old", Role::User, &["旧页"]);
        short.update(&[old, messages[0].clone()], 40, 6);
        assert_eq!(short.anchor.as_ref().unwrap().id, messages[0].id);
        assert_eq!(short.offset, 3);
        assert!(!short.unread());
        short.scroll(false);
        assert!(short.anchor.is_none());
        let mut single_line = Transcript::default();
        single_line.update(&messages, 40, 1);
        let before = single_line.offset;
        single_line.scroll(true);
        assert_eq!(single_line.offset, before - 1);
    }

    #[test]
    fn prepends_and_older_edits_preserve_anchor_without_unread() {
        let mut transcript = Transcript::default();
        let mut messages = history(12);
        transcript.update(&messages, 40, 6);
        transcript.scroll(true);
        let id = transcript.anchor.as_ref().unwrap().id.clone();
        let line = transcript.anchor.as_ref().unwrap().line;
        messages.splice(0..0, [message("old", Role::User, &["更早历史"])]);
        transcript.update(&messages, 40, 6);
        assert_eq!(
            transcript.anchor,
            Some(Anchor {
                id: id.clone(),
                line
            })
        );
        assert!(!transcript.unread());
        messages[0].blocks[0].push_str("\n更多旧内容");
        transcript.update(&messages, 40, 6);
        assert_eq!(
            transcript.anchor,
            Some(Anchor {
                id: id.clone(),
                line
            })
        );
        assert!(!transcript.unread());
        messages.last_mut().unwrap().blocks.push(String::new());
        transcript.update(&messages, 40, 6);
        assert!(!transcript.unread());
        messages.last_mut().unwrap().blocks[0].push_str("\n更新");
        transcript.update(&messages, 40, 6);
        assert_eq!(transcript.anchor, Some(Anchor { id, line }));
        assert!(transcript.unread());
    }

    #[test]
    fn streaming_completion_and_reopen_keep_relative_message_line() {
        let mut transcript = Transcript::default();
        let body = (0..30)
            .map(|i| format!("**第{i}行**"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut msg = message("stream", Role::Assistant, &[&body]);
        msg.streaming = Some(0);
        transcript.update(std::slice::from_ref(&msg), 40, 6);
        transcript.scroll(true);
        let line = transcript.anchor.as_ref().unwrap().line;
        msg.streaming = None;
        transcript.update(std::slice::from_ref(&msg), 30, 6);
        assert_eq!(transcript.anchor.as_ref().unwrap().line, line);
        assert!(!transcript.unread());
        msg.blocks[0].push_str("\n收起期间继续生成");
        transcript.update(std::slice::from_ref(&msg), 30, 6);
        assert_eq!(transcript.anchor.as_ref().unwrap().line, line);
        assert!(transcript.unread());
    }

    #[test]
    fn renders_only_viewport_and_zero_area_does_not_reset_reading() {
        let mut transcript = Transcript::default();
        let messages = history(20);
        let mut terminal = Terminal::new(TestBackend::new(24, 4)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                transcript.render(frame, area, &messages);
            })
            .unwrap();
        assert_eq!(transcript.offset, transcript.total - 4);
        transcript.scroll(true);
        let offset = transcript.offset;
        terminal
            .draw(|frame| transcript.render(frame, Rect::default(), &[]))
            .unwrap();
        assert_eq!(transcript.offset, offset);
        assert_eq!(transcript.height, 4);
        terminal
            .draw(|frame| {
                let area = frame.area();
                transcript.render(frame, area, &messages);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = buffer
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("body 18"));
        assert!(!text.contains("body 0"));
    }
}
