use std::time::SystemTime;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    prelude::*,
    widgets::{Clear, Paragraph},
};
use tui_textarea::TextArea;

use super::state::{AnnotationTarget, CursorLine};
use super::theme;

/// Result of handling input in the annotation editor
pub enum AnnotationEditorResult {
    /// Continue editing
    Continue,
    /// Save the annotation
    Save,
    /// Send just this draft without adding it to the saved annotations.
    Send,
    /// Cancel editing
    Cancel,
    /// Delete the annotation (when editing an existing annotation and content is emptied)
    Delete,
}

const MIN_INNER_LINES: usize = 3;
const EDITOR_PADDING: u16 = 4; // Gutter, left border, space, right border.

pub(super) fn annotation_top_border(
    cursor: CursorLine,
    width: usize,
    has_gutter: bool,
    style: Style,
) -> Line<'static> {
    let gutter = if has_gutter { '▍' } else { ' ' };
    let mut label = format!(" Cursor: {cursor} ");
    if label.len() > width {
        label = cursor.to_string();
    }
    let title = if label.len() <= width { &label } else { "" };
    Line::styled(format!("{gutter}┌{title:─<width$}┐"), style)
}

/// Inline editor for the focused hunk's annotation.
pub struct AnnotationEditor<'a> {
    textarea: TextArea<'a>,
    pub filename: String,
    pub target: AnnotationTarget,
    /// If editing an existing annotation, its id
    pub id: Option<u64>,
    pub send_immediately: bool,
    /// Original creation time (preserved when editing)
    original_created_at: Option<SystemTime>,
}

/// Screen rows for one frame. Editing and submission use only the original TextArea.
pub(super) struct EditorLayout<'a> {
    pub editor: &'a AnnotationEditor<'a>,
    rows: Vec<Line<'static>>,
    cursor: Option<Position>,
}

impl<'a> AnnotationEditor<'a> {
    pub fn new(filename: String, target: AnnotationTarget) -> Self {
        Self {
            textarea: TextArea::default(),
            filename,
            target,
            id: None,
            send_immediately: false,
            original_created_at: None,
        }
    }

    pub fn with_existing(mut self, id: u64, content: &str, created_at: SystemTime) -> Self {
        self.textarea = TextArea::new(content.lines().map(String::from).collect());
        self.id = Some(id);
        self.original_created_at = Some(created_at);

        self.textarea.move_cursor(tui_textarea::CursorMove::Bottom);
        self.textarea.move_cursor(tui_textarea::CursorMove::End);

        self
    }

    pub fn content(&self) -> String {
        self.textarea.lines().join("\n")
    }

    pub fn is_empty(&self) -> bool {
        self.content().trim().is_empty()
    }

    pub fn created_at(&self) -> SystemTime {
        self.original_created_at.unwrap_or_else(SystemTime::now)
    }

    pub fn handle_input(&mut self, key: KeyEvent) -> AnnotationEditorResult {
        match key.code {
            KeyCode::Esc => AnnotationEditorResult::Cancel,

            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                AnnotationEditorResult::Cancel
            }

            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.send_immediately {
                    // Only an explicit Enter should send a message to OpenCode.
                    AnnotationEditorResult::Continue
                } else if self.is_empty() {
                    if self.id.is_some() {
                        AnnotationEditorResult::Delete
                    } else {
                        AnnotationEditorResult::Cancel
                    }
                } else {
                    AnnotationEditorResult::Save
                }
            }

            KeyCode::Enter => {
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL)
                {
                    self.textarea.insert_char('\n');
                    AnnotationEditorResult::Continue
                } else if self.is_empty() {
                    if self.id.is_some() {
                        AnnotationEditorResult::Delete
                    } else {
                        AnnotationEditorResult::Cancel
                    }
                } else if self.send_immediately {
                    AnnotationEditorResult::Send
                } else {
                    AnnotationEditorResult::Save
                }
            }

            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.textarea.insert_char('\n');
                AnnotationEditorResult::Continue
            }

            KeyCode::Backspace if key.modifiers.contains(KeyModifiers::SUPER) => {
                self.textarea.delete_line_by_head();
                AnnotationEditorResult::Continue
            }

            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.textarea.delete_line_by_head();
                AnnotationEditorResult::Continue
            }

            _ => {
                self.textarea.input(key);
                AnnotationEditorResult::Continue
            }
        }
    }

    pub(super) fn layout(&self, panel: Rect, focused: bool) -> EditorLayout<'_> {
        let width = usize::from(panel.width.saturating_sub(EDITOR_PADDING).max(1));
        let height = usize::from(panel.height.saturating_sub(3)); // Borders and hint.
        let (rows, cursor) = layout_input(&self.textarea, width, height, focused);
        EditorLayout {
            editor: self,
            rows,
            cursor,
        }
    }
}

/// Wrap a draft into terminal cells without changing its text or character cursor.
pub(super) fn layout_input(
    textarea: &TextArea<'_>,
    width: usize,
    height: usize,
    focused: bool,
) -> (Vec<Line<'static>>, Option<Position>) {
    let cursor = textarea.cursor();
    let selection = textarea.selection_range();
    let ui = &theme::get().ui;
    let tab = " ".repeat(usize::from(textarea.tab_length()).max(1));
    let mut rows = Vec::new();
    let mut cursor_row = 0;
    let mut cursor_col = 0;

    for (row, text) in textarea.lines().iter().enumerate() {
        let mut line = Line::default();
        let mut cells = 0;
        let mut col = 0;
        // An end-of-line cursor needs its own cell, even on an exactly full row.
        let end_cell = (cursor.0 == row && cursor.1 == text.chars().count())
            || selection.is_some_and(|(start, end)| start.0 <= row && row < end.0);
        let span = Span::raw(text.as_str());
        for symbol in span
            .styled_graphemes(Style::default())
            .map(|g| g.symbol)
            .chain(end_cell.then_some(" "))
        {
            // TextArea indexes characters; the terminal displays graphemes in cells.
            let next = col + symbol.chars().count();
            let symbol = if symbol == "\t" {
                &tab[cells % tab.len()..]
            } else {
                symbol
            };
            let size = Span::raw(symbol).width();
            if cells > 0 && cells + size > width {
                rows.push(std::mem::take(&mut line));
                cells = 0;
            }
            if cursor.0 == row && (col..next).contains(&cursor.1) {
                cursor_row = rows.len();
                cursor_col = cells;
            }
            let selected = selection.is_some_and(|(start, end)| (start..end).contains(&(row, col)));
            let style = if selected {
                Style::default().bg(ui.selection_bg).fg(ui.selection_fg)
            } else {
                Style::default()
            };
            if let Some(last) = line.spans.last_mut().filter(|s| s.style == style) {
                last.content.to_mut().push_str(symbol);
            } else {
                line.push_span(Span::styled(symbol.to_owned(), style));
            }
            cells += size;
            col = next;
        }
        rows.push(line);
    }

    let top = (cursor_row + 1).saturating_sub(height);
    (
        rows.into_iter().skip(top).take(height).collect(),
        (focused && height > 0)
            .then(|| Position::new(cursor_col as u16, (cursor_row - top) as u16)),
    )
}

impl EditorLayout<'_> {
    pub fn desired_height(&self) -> usize {
        self.rows.len().max(MIN_INNER_LINES) + 3
    }

    /// Render the editor as an overlay at `area`. `accent` is the border color,
    /// `bg` the panel background. When `has_gutter` is true a `▍` indicator is
    /// painted on the leftmost column (matches saved line-range overlays).
    ///
    /// The box itself takes `area.height - 1` rows; the final row is a dim
    /// action hint floating below the box.
    pub fn render_inline(
        &self,
        frame: &mut Frame,
        area: Rect,
        accent: Color,
        bg: Color,
        has_gutter: bool,
    ) {
        if area.height < 4 || area.width <= EDITOR_PADDING {
            return;
        }

        let t = theme::get();
        let border_style = Style::default().fg(accent);
        let indicator_style = Style::default().fg(accent);
        let row_bg = Style::default().bg(bg);

        frame.render_widget(Clear, area);

        // The bordered box occupies all rows except the last (which is the hint).
        let box_height = area.height - 1;
        let border_width = area.width.saturating_sub(3) as usize;

        // Top border
        let top = annotation_top_border(
            self.editor.target.cursor,
            border_width,
            has_gutter,
            border_style,
        );
        frame.render_widget(
            Paragraph::new(top).style(row_bg),
            Rect::new(area.x, area.y, area.width, 1),
        );

        // Middle rows: gutter + left bar + wrapped text + right bar
        let middle_rows = box_height.saturating_sub(2);
        let inner_w = area.width - EDITOR_PADDING;
        for row in 0..middle_rows {
            let y = area.y + 1 + row;
            let prefix = if has_gutter {
                Line::from(vec![
                    Span::styled("▍", indicator_style),
                    Span::styled("│ ", border_style),
                ])
            } else {
                Line::from(vec![Span::styled(" │ ", border_style)])
            };
            frame.render_widget(
                Paragraph::new(prefix).style(row_bg),
                Rect::new(area.x, y, 3, 1),
            );
            let inner = Rect::new(area.x + 3, y, inner_w, 1);
            frame.buffer_mut().set_style(inner, row_bg);
            if let Some(line) = self.rows.get(usize::from(row)) {
                frame.render_widget(line, inner);
                // The terminal uses its native cursor to position IME preedit and candidates.
                if let Some(cursor) = self.cursor.filter(|p| p.y == row && p.x < inner.width) {
                    frame.set_cursor_position((inner.x + cursor.x, y));
                }
            }
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled("│", border_style))).style(row_bg),
                Rect::new(area.x + area.width - 1, y, 1, 1),
            );
        }

        // Clean bottom border
        let bottom = if has_gutter {
            Line::from(vec![
                Span::styled("▍", indicator_style),
                Span::styled(format!("└{}┘", "─".repeat(border_width)), border_style),
            ])
        } else {
            Line::from(vec![Span::styled(
                format!(" └{}┘", "─".repeat(border_width)),
                border_style,
            )])
        };
        frame.render_widget(
            Paragraph::new(bottom).style(row_bg),
            Rect::new(area.x, area.y + box_height - 1, area.width, 1),
        );

        // Hint row floating below the box, right-aligned with a soft tone.
        let key_style = Style::default().fg(t.ui.text_secondary);
        let label_style = Style::default().fg(t.ui.border_unfocused);
        let sep_style = Style::default().fg(t.ui.border_unfocused);
        let action = if self.editor.send_immediately {
            " send"
        } else {
            " save"
        };
        let hint_spans = vec![
            Span::styled("Enter", key_style),
            Span::styled(action, label_style),
            Span::styled(" . ", sep_style),
            Span::styled("Esc", key_style),
            Span::styled(" cancel", label_style),
            Span::styled(" ", row_bg),
        ];
        let hint = Line::from(hint_spans).alignment(Alignment::Right);
        frame.render_widget(
            Paragraph::new(hint).style(row_bg),
            Rect::new(area.x, area.y + area.height - 1, area.width, 1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::diff::types::DiffPanelFocus;
    use ratatui::backend::TestBackend;

    #[test]
    fn terminal_cursor_tracks_wide_characters_and_wrapped_rows() {
        let target = AnnotationTarget {
            panel: DiffPanelFocus::New,
            start_line: 1,
            end_line: 1,
            cursor: CursorLine::New(1),
        };
        let mut editor = AnnotationEditor::new("file".into(), target);
        let mut terminal = Terminal::new(TestBackend::new(20, 10)).unwrap();
        let area = Rect::new(5, 2, 8, 6); // Four text cells per row, starting at (8, 3).
        for (key, position) in [
            (KeyCode::Char('a'), (9, 3)),
            (KeyCode::Char('中'), (11, 3)),
            (KeyCode::Char('文'), (10, 4)),
            (KeyCode::Char('字'), (8, 5)),
            (KeyCode::Left, (10, 4)),
            (KeyCode::Left, (8, 4)),
            (KeyCode::Left, (9, 3)),
        ] {
            editor.handle_input(KeyEvent::new(key, KeyModifiers::NONE));
            let layout = editor.layout(area, true);
            terminal
                .draw(|frame| layout.render_inline(frame, area, Color::Blue, Color::Black, true))
                .unwrap();
            terminal.backend_mut().assert_cursor_position(position);
        }
        assert!(editor.layout(area, false).cursor.is_none());
    }

    #[test]
    fn soft_wrap_keeps_the_cursor_visible_without_editing_the_draft() {
        let target = AnnotationTarget {
            panel: DiffPanelFocus::New,
            start_line: 1,
            end_line: 1,
            cursor: CursorLine::New(1),
        };
        let text = "abc中文e\u{301}fg\n12345678";
        let mut editor = AnnotationEditor::new("file".into(), target).with_existing(
            1,
            text,
            SystemTime::UNIX_EPOCH,
        );
        let rows = |panel| {
            editor
                .layout(panel, true)
                .rows
                .iter()
                .map(Line::to_string)
                .collect::<Vec<_>>()
        };
        // Four cells: never split a wide glyph or separate a combining accent.
        assert_eq!(
            rows(Rect::new(0, 0, 8, 12)),
            ["abc", "中文", "e\u{301}fg", "1234", "5678", " "]
        );
        let narrow = Rect::new(0, 0, 8, 6);
        assert_eq!(rows(narrow), ["1234", "5678", " "]);
        assert_eq!(
            editor.layout(narrow, true).cursor,
            Some(Position::new(0, 2))
        );
        assert_eq!(
            rows(Rect::new(0, 0, 16, 6)),
            ["abc中文e\u{301}fg", "12345678 "]
        );
        editor.handle_input(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        let layout = editor.layout(narrow, true);
        assert_eq!(layout.rows[2].to_string(), "e\u{301}fg");
        assert_eq!(layout.cursor, Some(Position::new(2, 2)));
        assert!(layout.rows[2].spans.iter().all(|s| s.style.bg.is_none()));
        assert_eq!(editor.content(), text);
    }
}
