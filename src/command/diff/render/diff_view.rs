use std::collections::HashSet;

use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Paragraph},
};

use crate::command::diff::annotation::{annotation_top_border, AnnotationEditor, EditorLayout};
use crate::command::diff::chat::Attach;
use crate::command::diff::context::{compute_context_lines, ContextLine};
use crate::command::diff::highlight::{highlight_line_spans, FileHighlighter};
use crate::command::diff::search::{MatchPanel, SearchState};
use crate::command::diff::state::{
    Annotation, AnnotationTarget, DiffOverview, DiffViewport, TreeCache,
};
use crate::command::diff::theme;

/// One overlay slot in the rendered diff: either a saved annotation or the
/// active inline editor (new or editing an existing annotation).
enum OverlaySlot<'a, 'e> {
    Saved(&'a Annotation),
    Editor(EditorLayout<'e>),
}

impl<'a, 'e> OverlaySlot<'a, 'e> {
    fn height(&self) -> usize {
        match self {
            OverlaySlot::Saved(a) => a.content.lines().count() + 2,
            OverlaySlot::Editor(e) => e.desired_height(),
        }
    }

    fn target(&self) -> &AnnotationTarget {
        match self {
            OverlaySlot::Saved(a) => &a.target,
            OverlaySlot::Editor(e) => &e.editor.target,
        }
    }

    fn follows(&self, line: &DiffLine) -> bool {
        let target = self.target();
        line.line_number(target.panel) == Some(target.end_line)
    }
}

// The reading cursor can be far from the hunk being reviewed. Keep the editor
// on screen without moving the cursor or changing the annotation's target.
fn keep_editor_visible<'a, 'e>(
    overlays: &mut Vec<(usize, &'a OverlaySlot<'a, 'e>)>,
    slots: &'a [OverlaySlot<'a, 'e>],
    height: usize,
) {
    let Some(editor) = slots
        .iter()
        .find(|slot| matches!(slot, OverlaySlot::Editor(_)))
    else {
        return;
    };
    let last = height.saturating_sub(editor.height());
    match overlays
        .iter_mut()
        .find(|(_, slot)| matches!(slot, OverlaySlot::Editor(_)))
    {
        Some((row, _)) => *row = (*row).min(last),
        None => overlays.push((last, editor)),
    }
}

/// Build the line-range overlay slot list for a given file.
fn build_line_slots<'a, 'e>(
    saved: impl Iterator<Item = &'a Annotation>,
    editor: Option<EditorLayout<'e>>,
) -> Vec<OverlaySlot<'a, 'e>> {
    let edit_id = editor.as_ref().and_then(|layout| layout.editor.id);
    let mut slots: Vec<OverlaySlot<'a, 'e>> = saved
        .filter(|a| Some(a.id) != edit_id)
        .map(OverlaySlot::Saved)
        .collect();
    if let Some(e) = editor {
        slots.push(OverlaySlot::Editor(e));
    }
    slots
}
use crate::command::diff::types::{
    ChangeType, DiffFullscreen, DiffLine, DiffPanelFocus, DiffViewSettings, FileDiff, FocusedPanel,
    InlineSegment, Selection, SelectionMode, SidebarItem,
};
use crate::command::diff::PrInfo;

use super::footer::{attach_line, render_footer, FooterData};
use super::sidebar::{render_overview, render_sidebar};

/// Render the header bar for stacked diff mode showing commit info with navigation arrows
fn render_stacked_header(
    frame: &mut Frame,
    area: Rect,
    commit: Option<&StackedCommitInfo>,
    index: usize,
    total: usize,
    vcs_name: &str,
) {
    let t = theme::get();
    let bg = t.ui.bg;

    let can_go_prev = index > 0;
    let can_go_next = index < total.saturating_sub(1);

    // Styles for arrows and hints
    let active_style = Style::default().fg(t.ui.text_primary).bg(bg);
    let dimmed_style = Style::default().fg(t.ui.text_muted).bg(bg);

    let left_style = if can_go_prev {
        active_style
    } else {
        dimmed_style
    };
    let right_style = if can_go_next {
        active_style
    } else {
        dimmed_style
    };

    // Commit info - for jj show change_id, for git show short SHA
    let (commit_id_label, commit_msg) = if let Some(c) = commit {
        let id_str = if let Some(ref change_id) = c.change_id {
            // jj: show change_id (first 8 chars) + short commit id
            format!("{} {}", &change_id[..8.min(change_id.len())], c.short_id)
        } else {
            // git: just show short SHA
            c.short_id.clone()
        };
        (id_str, c.summary.clone())
    } else {
        ("?".to_string(), "No commit".to_string())
    };

    // Build center content: [jj] [1/6]  id  message
    let vcs_indicator = format!(" {} ", vcs_name);
    let nav_indicator = format!(" {}/{} ", index + 1, total);
    let id_label = format!(" {} ", commit_id_label);

    // Reserve space for arrows, hints, vcs indicator, and id
    let available_for_msg =
        (area.width as usize).saturating_sub(60 + vcs_indicator.len() + id_label.len());

    let truncated_msg = if commit_msg.len() > available_for_msg {
        format!(
            "{}...",
            &commit_msg[..available_for_msg.saturating_sub(3).max(0)]
        )
    } else {
        commit_msg
    };

    // Build center spans: [vcs] [1/6] [id] message
    let badge_style = Style::default().bg(t.ui.footer_branch_bg);
    let spacer_style = Style::default().bg(bg);
    let center_spans = vec![
        Span::styled(&vcs_indicator, badge_style.fg(t.ui.text_muted)),
        Span::styled(" ", spacer_style),
        Span::styled(&nav_indicator, badge_style.fg(t.ui.highlight)),
        Span::styled(" ", spacer_style),
        Span::styled(&id_label, badge_style.fg(t.ui.footer_branch_fg)),
        Span::styled("  ", spacer_style),
        Span::styled(
            &truncated_msg,
            Style::default().fg(t.ui.text_secondary).bg(bg),
        ),
    ];

    // Calculate widths for centering
    let center_width: usize = vcs_indicator.len()
        + 1
        + nav_indicator.len()
        + 1
        + id_label.len()
        + 2
        + truncated_msg.chars().count();
    // " ‹ " + " ctrl+h " = 12 chars, same for right side
    let side_width = 12;

    let total_content_width = side_width * 2 + center_width;
    let total_padding = (area.width as usize).saturating_sub(total_content_width);
    let left_padding = total_padding / 2;
    let right_padding = total_padding - left_padding;

    // Build final line with centered content
    let mut spans = vec![
        // Left side: arrow and hint
        Span::styled(" ‹ ", left_style),
        Span::styled(" ctrl+h ", dimmed_style),
        // Left padding
        Span::styled(" ".repeat(left_padding), Style::default().bg(bg)),
    ];

    // Add center content
    spans.extend(center_spans);

    // Right padding and right side
    spans.push(Span::styled(
        " ".repeat(right_padding),
        Style::default().bg(bg),
    ));
    spans.push(Span::styled(" ctrl+l ", dimmed_style));
    spans.push(Span::styled(" › ", right_style));

    let header = Paragraph::new(Line::from(spans)).style(Style::default().bg(bg));
    frame.render_widget(header, area);
}

/// Generates a diagonal stripe pattern for empty placeholder lines in the diff view.
/// The pattern uses forward slashes to create a visual distinction for empty areas.
fn generate_stripe_pattern(width: usize) -> String {
    "╱".repeat(width)
}

/// Append a trailing span of bg-colored spaces so the line fills `target_width` cells.
/// Used so diff line backgrounds extend to the right edge of the panel even when the
/// content is shorter than the viewport or scrolled horizontally.
fn pad_line_bg<'a>(mut spans: Vec<Span<'a>>, target_width: usize, bg: Color) -> Vec<Span<'a>> {
    let current: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    if current < target_width {
        spans.push(Span::styled(
            " ".repeat(target_width - current),
            Style::default().bg(bg),
        ));
    }
    spans
}

fn diff_spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| s.content.chars().count()).sum()
}

fn styled_chars(spans: Vec<Span<'_>>) -> Vec<(char, Style)> {
    spans
        .into_iter()
        .flat_map(|span| {
            let style = span.style;
            span.content
                .to_string()
                .chars()
                .map(move |ch| (ch, style))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn chars_to_spans(chars: &[(char, Style)]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut iter = chars.iter();
    let Some(&(first_ch, first_style)) = iter.next() else {
        return spans;
    };

    let mut current_style = first_style;
    let mut buffer = String::from(first_ch);
    for &(ch, style) in iter {
        if style == current_style {
            buffer.push(ch);
        } else {
            spans.push(Span::styled(std::mem::take(&mut buffer), current_style));
            buffer.push(ch);
            current_style = style;
        }
    }
    spans.push(Span::styled(buffer, current_style));
    spans
}

fn leading_indent_width_chars(chars: &[(char, Style)]) -> usize {
    chars.iter().take_while(|(ch, _)| *ch == ' ').count()
}

fn wrap_break_len(chars: &[(char, Style)], max_width: usize) -> (usize, usize) {
    if chars.len() <= max_width {
        return (chars.len(), chars.len());
    }

    let mut break_at = max_width;
    for idx in 1..=max_width.min(chars.len().saturating_sub(1)) {
        if chars[idx].0.is_whitespace() {
            break_at = idx;
        }
    }

    if break_at <= max_width
        && chars
            .get(break_at)
            .is_some_and(|(ch, _)| ch.is_whitespace())
    {
        let mut next_start = break_at;
        while next_start < chars.len() && chars[next_start].0.is_whitespace() {
            next_start += 1;
        }
        (break_at, next_start)
    } else {
        (max_width, max_width)
    }
}

fn wrapped_chunks(
    chars: &[(char, Style)],
    width: usize,
    indent: usize,
) -> impl Iterator<Item = &[(char, Style)]> {
    let mut start = 0;
    std::iter::from_fn(move || {
        let remaining = &chars[start..];
        if remaining.is_empty() {
            return None;
        }
        let available = if start == 0 { width } else { width - indent };
        let (take, advance) = wrap_break_len(remaining, available);
        start += advance;
        Some(&remaining[..take])
    })
}

fn wrapped_height(line: &Option<(usize, String)>, panel_width: usize, indicator: bool) -> usize {
    let Some((number, text)) = line else {
        return 1;
    };
    let digits = (number.ilog10() as usize + 1).max(4);
    let width = panel_width
        .saturating_sub(digits + 2 + usize::from(indicator))
        .max(1);
    if panel_width == 0 || text.len() <= width {
        return 1;
    }
    let chars = styled_chars(vec![Span::raw(text)]);
    let indent = leading_indent_width_chars(&chars).min(width - 1);
    wrapped_chunks(&chars, width, indent).count()
}

fn wrapped_diff_lines(
    prefix_spans: Vec<Span<'_>>,
    content_spans: Vec<Span<'_>>,
    target_width: usize,
    bg: Color,
    wrap: bool,
) -> Vec<Line<'static>> {
    if !wrap {
        let mut spans: Vec<Span<'static>> = Vec::new();
        spans.extend(
            prefix_spans
                .into_iter()
                .map(|s| Span::styled(s.content.to_string(), s.style)),
        );
        spans.extend(
            content_spans
                .into_iter()
                .map(|s| Span::styled(s.content.to_string(), s.style)),
        );
        return vec![Line::from(pad_line_bg(spans, target_width, bg))];
    }

    let prefix_width = diff_spans_width(&prefix_spans);
    let content_width = target_width
        .saturating_sub(prefix_width)
        .saturating_sub(1)
        .max(1);
    let chars = styled_chars(content_spans);
    let prefix: Vec<Span<'static>> = prefix_spans
        .iter()
        .map(|s| Span::styled(s.content.to_string(), s.style))
        .collect();
    let blank_prefix: Vec<Span<'static>> = prefix_spans
        .iter()
        .filter_map(|span| {
            let width = span.content.chars().count();
            (width > 0).then(|| Span::styled(" ".repeat(width), span.style))
        })
        .collect();

    if chars.is_empty() {
        return vec![Line::from(pad_line_bg(prefix, target_width, bg))];
    }

    let indent = leading_indent_width_chars(&chars).min(content_width.saturating_sub(1));
    let indent_span =
        (indent > 0).then(|| Span::styled(" ".repeat(indent), Style::default().bg(bg)));

    let mut lines = Vec::new();
    for (i, chunk) in wrapped_chunks(&chars, content_width, indent).enumerate() {
        let mut line_spans = if i == 0 {
            prefix.clone()
        } else {
            let mut spans = blank_prefix.clone();
            if let Some(indent_span) = &indent_span {
                spans.push(indent_span.clone());
            }
            spans
        };
        line_spans.extend(chars_to_spans(chunk));
        lines.push(Line::from(pad_line_bg(line_spans, target_width, bg)));
    }

    lines
}

fn push_wrapped_diff_line(
    lines: &mut Vec<Line<'static>>,
    prefix_spans: Vec<Span<'_>>,
    content_spans: Vec<Span<'_>>,
    target_width: usize,
    bg: Color,
    wrap: bool,
    is_cursor: bool,
) {
    let gutter = prefix_spans.len();
    let mut rows = wrapped_diff_lines(prefix_spans, content_spans, target_width, bg, wrap);
    if is_cursor {
        for row in &mut rows {
            for span in row.spans.iter_mut().skip(gutter) {
                span.style = span.style.add_modifier(Modifier::UNDERLINED);
            }
        }
    }
    lines.extend(rows);
}

fn blank_diff_line(width: usize, bg: Color) -> Line<'static> {
    Line::from(vec![Span::styled(
        " ".repeat(width),
        Style::default().bg(bg),
    )])
}

pub(super) fn expand_tabs_in_spans<'a>(spans: Vec<Span<'a>>, tab_width: usize) -> Vec<Span<'a>> {
    if tab_width == 0 {
        let mut col = 0;
        return spans
            .into_iter()
            .map(|span| {
                if !span.content.contains('\t') {
                    col += span.content.chars().count();
                    return span;
                }
                let mut buf = String::new();
                for ch in span.content.chars() {
                    if ch == '\t' {
                        continue;
                    }
                    buf.push(ch);
                    col += 1;
                }
                Span::styled(buf, span.style)
            })
            .collect();
    }

    let mut col = 0;
    let mut out: Vec<Span<'a>> = Vec::with_capacity(spans.len());
    for span in spans {
        if !span.content.contains('\t') {
            col += span.content.chars().count();
            out.push(span);
            continue;
        }
        let mut buf = String::new();
        for ch in span.content.chars() {
            if ch == '\t' {
                let spaces = tab_width - (col % tab_width);
                for _ in 0..spaces {
                    buf.push(' ');
                }
                col += spaces;
            } else {
                buf.push(ch);
                col += 1;
            }
        }
        out.push(Span::styled(buf, span.style));
    }
    out
}

fn apply_search_highlight<'a>(
    text: &str,
    filename: &str,
    bg: Option<Color>,
    match_ranges: &[(usize, usize, bool)],
    highlighter: Option<&FileHighlighter>,
    line_number: Option<usize>,
    tab_width: usize,
) -> Vec<Span<'a>> {
    let t = theme::get();

    // Use FileHighlighter if available for proper multi-line construct highlighting
    let base_spans = if let (Some(hl), Some(line_num)) = (highlighter, line_number) {
        let spans = hl.get_line_spans(line_num, bg);
        if spans.is_empty() {
            // Fallback if highlighter doesn't have this line
            highlight_line_spans(text, filename, bg)
        } else {
            spans
        }
    } else {
        highlight_line_spans(text, filename, bg)
    };
    let base_spans = expand_tabs_in_spans(base_spans, tab_width);

    if match_ranges.is_empty() {
        return base_spans;
    }
    let mut result: Vec<Span<'a>> = Vec::new();
    let mut char_pos = 0;

    for span in base_spans {
        let span_text = span.content.to_string();
        let span_len = span_text.len();
        let span_end = char_pos + span_len;

        let mut current_pos = 0;
        let mut remaining = span_text.as_str();

        for &(match_start, match_end, is_current) in match_ranges {
            if match_end <= char_pos || match_start >= span_end {
                continue;
            }

            let rel_start = match_start.saturating_sub(char_pos);
            let rel_end = (match_end - char_pos).min(span_len);

            if rel_start > current_pos {
                let before = &remaining[..(rel_start - current_pos)];
                if !before.is_empty() {
                    result.push(Span::styled(before.to_string(), span.style));
                }
            }

            let match_portion_start = rel_start.max(current_pos) - current_pos;
            let match_portion_end = rel_end - current_pos;
            if match_portion_end > match_portion_start {
                let match_text = &remaining[match_portion_start..match_portion_end];
                if !match_text.is_empty() {
                    let (fg, bg) = if is_current {
                        (t.ui.search_current_fg, t.ui.search_current_bg)
                    } else {
                        (t.ui.search_match_fg, t.ui.search_match_bg)
                    };
                    result.push(Span::styled(
                        match_text.to_string(),
                        Style::default().fg(fg).bg(bg).bold(),
                    ));
                }
            }

            remaining = &remaining[(rel_end - current_pos).min(remaining.len())..];
            current_pos = rel_end;
        }

        if !remaining.is_empty() {
            result.push(Span::styled(remaining.to_string(), span.style));
        }

        char_pos = span_end;
    }

    result
}

/// Convert InlineSegments to emphasis ranges (start, end) positions.
fn segments_to_emphasis_ranges(segments: &[InlineSegment]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut pos = 0;
    for segment in segments {
        let len = segment.text.len();
        if segment.emphasized {
            ranges.push((pos, pos + len));
        }
        pos += len;
    }
    ranges
}

/// Check if a color is "muted" (low luminosity) and would have poor contrast
/// on a colored background. Returns true for grays and dark colors.
fn is_muted_color(color: Color) -> bool {
    match color {
        Color::Rgb(r, g, b) => {
            // Calculate relative luminance (simplified)
            let luminance = (r as u32 * 299 + g as u32 * 587 + b as u32 * 114) / 1000;
            // Also check if it's grayish (low saturation)
            let max = r.max(g).max(b);
            let min = r.min(g).min(b);
            let saturation = if max == 0 {
                0
            } else {
                (max - min) as u32 * 100 / max as u32
            };
            // Muted = low luminance OR (medium luminance AND low saturation)
            luminance < 140 || (luminance < 180 && saturation < 30)
        }
        Color::DarkGray | Color::Gray => true,
        _ => false,
    }
}

/// Boost a muted foreground color to improve contrast on emphasized backgrounds.
fn boost_muted_fg(fg: Color, default_text: Color) -> Color {
    if is_muted_color(fg) {
        // Use a brighter version - the default text color is usually good
        default_text
    } else {
        fg
    }
}

/// Apply syntax highlighting with word-level emphasis backgrounds.
/// This preserves syntax colors while overlaying emphasis backgrounds for changed words.
fn apply_word_emphasis_highlight<'a>(
    text: &str,
    filename: &str,
    line_bg: Option<Color>,
    word_emphasis_bg: Color,
    emphasis_ranges: &[(usize, usize)],
    search_ranges: &[(usize, usize, bool)],
    highlighter: Option<&FileHighlighter>,
    line_number: Option<usize>,
    tab_width: usize,
) -> Vec<Span<'a>> {
    let t = theme::get();

    // Get syntax-highlighted base spans
    let base_spans = if let (Some(hl), Some(line_num)) = (highlighter, line_number) {
        let spans = hl.get_line_spans(line_num, line_bg);
        if spans.is_empty() {
            highlight_line_spans(text, filename, line_bg)
        } else {
            spans
        }
    } else {
        highlight_line_spans(text, filename, line_bg)
    };
    let base_spans = expand_tabs_in_spans(base_spans, tab_width);

    if emphasis_ranges.is_empty() && search_ranges.is_empty() {
        return base_spans;
    }

    let mut result: Vec<Span<'a>> = Vec::new();
    let mut byte_pos = 0;

    for span in base_spans {
        let span_text = span.content.to_string();
        let span_byte_len = span_text.len();

        // Build a list of (byte_offset, char) for safe UTF-8 iteration
        let char_indices: Vec<(usize, char)> = span_text.char_indices().collect();
        if char_indices.is_empty() {
            byte_pos += span_byte_len;
            continue;
        }

        let mut idx = 0;
        while idx < char_indices.len() {
            let (byte_offset, _) = char_indices[idx];
            let global_pos = byte_pos + byte_offset;

            // Check if we're in a search match (takes priority)
            let search_match = search_ranges
                .iter()
                .find(|(start, end, _)| global_pos >= *start && global_pos < *end);

            // Check if we're in an emphasis range
            let in_emphasis = emphasis_ranges
                .iter()
                .any(|(start, end)| global_pos >= *start && global_pos < *end);

            // Determine background and style for this character
            let (bg, fg, bold) = if let Some((_, _, is_current)) = search_match {
                if *is_current {
                    (t.ui.search_current_bg, t.ui.search_current_fg, true)
                } else {
                    (t.ui.search_match_bg, t.ui.search_match_fg, true)
                }
            } else if in_emphasis {
                // Emphasis: use word highlight background, boost muted fg colors for contrast
                let original_fg = span.style.fg.unwrap_or(t.syntax.default_text);
                let boosted_fg = boost_muted_fg(original_fg, t.syntax.default_text);
                (word_emphasis_bg, boosted_fg, false)
            } else {
                // Normal: use line background with original foreground
                (
                    span.style.bg.unwrap_or(line_bg.unwrap_or(Color::Reset)),
                    span.style.fg.unwrap_or(t.syntax.default_text),
                    false,
                )
            };

            // Find the end of this run (same style)
            let mut run_end_idx = idx + 1;
            while run_end_idx < char_indices.len() {
                let (next_byte_offset, _) = char_indices[run_end_idx];
                let next_global_pos = byte_pos + next_byte_offset;

                let next_search = search_ranges
                    .iter()
                    .find(|(start, end, _)| next_global_pos >= *start && next_global_pos < *end);

                let next_in_emphasis = emphasis_ranges
                    .iter()
                    .any(|(start, end)| next_global_pos >= *start && next_global_pos < *end);

                let same_style = match (search_match, next_search) {
                    (Some((_, _, c1)), Some((_, _, c2))) => c1 == c2,
                    (None, None) => in_emphasis == next_in_emphasis,
                    _ => false,
                };

                if !same_style {
                    break;
                }
                run_end_idx += 1;
            }

            // Get the byte range for this run
            let run_start_byte = byte_offset;
            let run_end_byte = if run_end_idx < char_indices.len() {
                char_indices[run_end_idx].0
            } else {
                span_byte_len
            };

            // Push this run
            let run_text = &span_text[run_start_byte..run_end_byte];
            let mut style = Style::default().fg(fg).bg(bg);
            if bold {
                style = style.bold();
            }
            result.push(Span::styled(run_text.to_string(), style));

            idx = run_end_idx;
        }

        byte_pos += span_byte_len;
    }

    result
}

/// Selection tint color - a subtle blue that blends with any diff background
const SELECTION_TINT: Color = Color::Rgb(80, 120, 180);
const SELECTION_ALPHA: f32 = 0.4;

/// Blend a base background color with a selection tint.
#[inline]
fn blend_with_selection(base: Color) -> Color {
    match base {
        Color::Rgb(br, bg, bb) => {
            let Color::Rgb(sr, sg, sb) = SELECTION_TINT else {
                return base;
            };
            let r = ((br as f32) * (1.0 - SELECTION_ALPHA) + (sr as f32) * SELECTION_ALPHA) as u8;
            let g = ((bg as f32) * (1.0 - SELECTION_ALPHA) + (sg as f32) * SELECTION_ALPHA) as u8;
            let b = ((bb as f32) * (1.0 - SELECTION_ALPHA) + (sb as f32) * SELECTION_ALPHA) as u8;
            Color::Rgb(r, g, b)
        }
        _ => SELECTION_TINT,
    }
}

/// Check if a line position is within the selection range for a given panel.
/// Returns the column range that's selected on this line, or None if not selected.
#[inline]
fn get_selection_range_for_line(
    line_idx: usize,
    panel: DiffPanelFocus,
    selection: &Selection,
) -> Option<(usize, usize)> {
    if !selection.is_active() || selection.panel != panel {
        return None;
    }

    let (start, end) = selection.normalized_range();

    if line_idx < start.line || line_idx > end.line {
        return None;
    }

    match selection.mode {
        SelectionMode::Line => {
            // Line mode: entire line is selected
            Some((0, usize::MAX))
        }
        SelectionMode::Character => {
            if start.line == end.line {
                // Single line selection
                Some((start.column, end.column))
            } else if line_idx == start.line {
                // First line of multi-line selection
                Some((start.column, usize::MAX))
            } else if line_idx == end.line {
                // Last line of multi-line selection
                Some((0, end.column))
            } else {
                // Middle line - entire line selected
                Some((0, usize::MAX))
            }
        }
        SelectionMode::None => None,
    }
}

/// Apply selection highlighting to spans. Only processes spans if selection is active.
/// For efficiency, spans fully outside the selection range are passed through unchanged.
#[inline]
fn apply_selection_to_spans<'a>(
    spans: Vec<Span<'a>>,
    selection_range: Option<(usize, usize)>,
    default_bg: Color,
) -> Vec<Span<'a>> {
    let Some((sel_start, sel_end)) = selection_range else {
        return spans;
    };

    // Line mode or full line selected - apply to all spans (fast path)
    if sel_start == 0 && sel_end == usize::MAX {
        return spans
            .into_iter()
            .map(|span| {
                let bg = span.style.bg.unwrap_or(default_bg);
                Span::styled(span.content, span.style.bg(blend_with_selection(bg)))
            })
            .collect();
    }

    // Character mode - need to apply selection per-character
    let mut result = Vec::with_capacity(spans.len() * 2);
    let mut col = 0usize;

    for span in spans {
        let text = span.content.to_string();
        let span_len = text.chars().count();
        let span_end = col + span_len;

        // Fast path: span fully before or after selection
        if span_end <= sel_start || col >= sel_end {
            result.push(Span::styled(text, span.style));
            col = span_end;
            continue;
        }

        // Span intersects with selection - need to split
        let bg = span.style.bg.unwrap_or(default_bg);
        let selected_bg = blend_with_selection(bg);
        let chars: Vec<char> = text.chars().collect();

        // Part before selection
        if col < sel_start {
            let before_len = sel_start - col;
            let before: String = chars[..before_len].iter().collect();
            result.push(Span::styled(before, span.style));
        }

        // Selected part
        let sel_start_in_span = sel_start.saturating_sub(col);
        let sel_end_in_span = (sel_end - col).min(span_len);
        if sel_start_in_span < sel_end_in_span {
            let selected: String = chars[sel_start_in_span..sel_end_in_span].iter().collect();
            result.push(Span::styled(selected, span.style.bg(selected_bg)));
        }

        // Part after selection
        if sel_end < span_end {
            let after_start = sel_end - col;
            let after: String = chars[after_start..].iter().collect();
            result.push(Span::styled(after, span.style));
        }

        col = span_end;
    }

    result
}

/// Style configuration for rendering a diff line's gutter and background.
struct DiffLineStyle {
    old_bg: Option<Color>,
    old_gutter_bg: Option<Color>,
    old_gutter_fg: Option<Color>,
    new_bg: Option<Color>,
    new_gutter_bg: Option<Color>,
    new_gutter_fg: Option<Color>,
}

impl DiffLineStyle {
    fn for_change_type(
        change_type: ChangeType,
        bg: Color,
        t: &crate::command::diff::theme::Theme,
    ) -> Self {
        match change_type {
            ChangeType::Equal => Self {
                old_bg: Some(bg),
                old_gutter_bg: Some(bg),
                old_gutter_fg: Some(t.ui.line_number),
                new_bg: Some(bg),
                new_gutter_bg: Some(bg),
                new_gutter_fg: Some(t.ui.line_number),
            },
            ChangeType::Delete => Self {
                old_bg: Some(t.diff.deleted_bg),
                old_gutter_bg: Some(t.diff.deleted_gutter_bg),
                old_gutter_fg: Some(t.diff.deleted_gutter_fg),
                new_bg: None,
                new_gutter_bg: None,
                new_gutter_fg: None,
            },
            ChangeType::Insert => Self {
                old_bg: None,
                old_gutter_bg: None,
                old_gutter_fg: None,
                new_bg: Some(t.diff.added_bg),
                new_gutter_bg: Some(t.diff.added_gutter_bg),
                new_gutter_fg: Some(t.diff.added_gutter_fg),
            },
            ChangeType::Modified => Self {
                old_bg: Some(t.diff.deleted_bg),
                old_gutter_bg: Some(t.diff.deleted_gutter_bg),
                old_gutter_fg: Some(t.diff.deleted_gutter_fg),
                new_bg: Some(t.diff.added_bg),
                new_gutter_bg: Some(t.diff.added_gutter_bg),
                new_gutter_fg: Some(t.diff.added_gutter_fg),
            },
        }
    }
}

pub fn render_empty_state(frame: &mut Frame, watching: bool, attach: Attach<'_>) {
    let watch_hint = if watching {
        " (watching for changes...)"
    } else {
        ""
    };
    let block = Block::default()
        .title(" Git Review ")
        .borders(Borders::ALL)
        .title_bottom(
            attach_line(attach, frame.area().width.saturating_sub(2) as usize).right_aligned(),
        );
    let msg = Paragraph::new(format!("No changes detected.{}", watch_hint)).block(block);
    frame.render_widget(msg, frame.area());
}

fn render_context_lines(
    context: &[ContextLine],
    total_count: usize,
    lines: &mut Vec<Line>,
    filename: &str,
    highlighter: &FileHighlighter,
    tab_width: usize,
) {
    let t = theme::get();
    let context_bg = t.diff.context_bg;

    for i in 0..total_count {
        if let Some(cl) = context.get(i) {
            let prefix = format!("{:4} ~ ", cl.line_number);
            let mut spans: Vec<Span> = vec![Span::styled(
                prefix,
                Style::default().fg(t.ui.line_number).bg(context_bg),
            )];
            // Use FileHighlighter for proper multi-line construct highlighting
            let hl_spans = expand_tabs_in_spans(
                highlighter.get_line_spans(cl.line_number, Some(context_bg)),
                tab_width,
            );
            if hl_spans.is_empty() {
                // Fallback to line-by-line highlighting
                spans.extend(highlight_line_spans(
                    &cl.content,
                    filename,
                    Some(context_bg),
                ));
            } else {
                spans.extend(hl_spans);
            }
            lines.push(Line::from(spans));
        } else {
            lines.push(Line::from(vec![Span::styled(
                "     ~".to_string(),
                Style::default().fg(t.ui.line_number).bg(context_bg),
            )]));
        }
    }
}

use crate::vcs::StackedCommitInfo;

/// Compute side_by_side index ranges for line-range targets.
/// Returns `(first_sbs_idx, last_sbs_idx, panel)` for each target that has matching lines.
fn compute_target_index_ranges(
    slots: &[OverlaySlot],
    side_by_side: &[DiffLine],
) -> Vec<(usize, usize, DiffPanelFocus)> {
    let mut ranges = Vec::new();
    for slot in slots {
        let target = slot.target();
        let mut indices = side_by_side.iter().enumerate().filter_map(|(idx, line)| {
            let n = line.line_number(target.panel)?;
            (target.start_line..=target.end_line)
                .contains(&n)
                .then_some(idx)
        });
        if let Some(first) = indices.next() {
            ranges.push((first, indices.next_back().unwrap_or(first), target.panel));
        }
    }
    ranges
}

/// Check if a side_by_side index falls within any annotation range, optionally filtering by panel.
fn is_in_ann_range(
    sbs_idx: usize,
    panel: Option<DiffPanelFocus>,
    ranges: &[(usize, usize, DiffPanelFocus)],
) -> bool {
    ranges.iter().any(|(first, last, ann_panel)| {
        sbs_idx >= *first && sbs_idx <= *last && panel.map_or(true, |p| *ann_panel == p)
    })
}

fn annotation_indicator(in_annotation: bool, line_selected: bool) -> Span<'static> {
    let ui = &theme::get().ui;
    let indicator = if in_annotation {
        Span::styled("▍", Style::default().fg(ui.highlight))
    } else {
        Span::raw(" ")
    };
    if line_selected {
        indicator.bg(blend_with_selection(ui.bg))
    } else {
        indicator
    }
}

/// Mark hunk focus inside the existing number gutter, leaving the annotation column
/// and code untouched. On the empty side of a change, only a focused row needs a gutter.
fn line_number_span(
    number: Option<usize>,
    in_focused_hunk: bool,
    fg: Color,
    bg: Color,
    line_selected: bool,
) -> Option<Span<'static>> {
    let ui = &theme::get().ui;
    let text = match number {
        Some(n) => format!("{n:4} "),
        None if in_focused_hunk => "     ".to_owned(),
        None => return None,
    };
    let (fg, bg) = if in_focused_hunk {
        (ui.selection_fg, ui.selection_bg)
    } else {
        (fg, bg)
    };
    let bg = if line_selected {
        blend_with_selection(if bg == Color::Reset { ui.bg } else { bg })
    } else {
        bg
    };
    Some(Span::styled(text, Style::default().fg(fg).bg(bg)))
}

/// Render annotation overlays at specified positions.
///
/// This function renders annotation boxes that can span single or multiple panels.
/// The `content_x`, `content_start_y`, `content_width`, and `max_area` parameters
/// allow flexible positioning for both single-panel and side-by-side views.
///
/// Each overlay's screen rect is appended to `annotation_rects` so mouse handlers
/// can hit-test clicks against existing annotations.
#[allow(clippy::too_many_arguments)]
fn render_annotation_overlays(
    frame: &mut Frame,
    overlays: &[(usize, &Annotation)],
    content_x: u16,
    content_start_y: u16,
    content_width: u16,
    max_area: Rect,
    bg: Color,
    t: &crate::command::diff::theme::Theme,
    suppress_gutter: bool,
    annotation_rects: &mut Vec<(u64, Rect)>,
) {
    // Annotation accent color — a subtle but visible tint
    let ann_accent = t.ui.highlight;

    for (line_pos, annotation) in overlays {
        let screen_y = content_start_y + *line_pos as u16;
        let content_lines: Vec<&str> = annotation.content.lines().collect();
        let num_lines = content_lines.len() + 2; // +2 for top and bottom borders

        // Check if annotation is visible
        if screen_y >= max_area.y + max_area.height {
            continue;
        }

        let available_height = (max_area.y + max_area.height).saturating_sub(screen_y) as usize;
        if available_height == 0 {
            continue;
        }

        let overlay_height = num_lines.min(available_height) as u16;
        let overlay_area = Rect::new(content_x, screen_y, content_width, overlay_height);

        // Clear the area first
        frame.render_widget(ratatui::widgets::Clear, overlay_area);

        // Build annotation lines
        let mut ann_lines: Vec<Line> = Vec::new();
        let note_style = Style::default().fg(t.ui.text_secondary);
        let border_style_ann = Style::default().fg(ann_accent);
        let indicator_style = Style::default().fg(ann_accent);
        let border_width = content_width.saturating_sub(3) as usize;

        // For line-range annotations, show a gutter indicator connecting to the lines above.
        // Suppressed for new-panel annotations in side-by-side mode, where the indicator
        // is rendered on the shared border via buffer_mut() instead.
        let has_gutter = !suppress_gutter;

        // Add top border — gutter indicator continues into the box
        ann_lines.push(annotation_top_border(
            annotation.target.cursor,
            border_width,
            has_gutter,
            border_style_ann,
        ));

        // Add content lines
        for content_line in content_lines
            .iter()
            .take(available_height.saturating_sub(2))
        {
            let content_width_inner = border_width.saturating_sub(1);
            let padded_content = format!("{:<width$}", content_line, width = content_width_inner);
            if has_gutter {
                ann_lines.push(Line::from(vec![
                    Span::styled("▍", indicator_style),
                    Span::styled("│ ", border_style_ann),
                    Span::styled(padded_content, note_style),
                    Span::styled("│", border_style_ann),
                ]));
            } else {
                ann_lines.push(Line::from(vec![
                    Span::styled(" │ ", border_style_ann),
                    Span::styled(padded_content, note_style),
                    Span::styled("│", border_style_ann),
                ]));
            }
        }

        // Add bottom border with time if there's room
        if ann_lines.len() < available_height {
            let time_str = annotation.format_time();
            let time_with_padding = format!(" {} ", time_str);
            let time_len = time_with_padding.len();
            let dashes_before = border_width.saturating_sub(time_len + 1);
            if has_gutter {
                ann_lines.push(Line::from(vec![
                    Span::styled("▍", indicator_style),
                    Span::styled(format!("└{}", "─".repeat(dashes_before)), border_style_ann),
                    Span::styled(time_with_padding, Style::default().fg(t.ui.text_muted)),
                    Span::styled("─┘", border_style_ann),
                ]));
            } else {
                ann_lines.push(Line::from(vec![
                    Span::styled(format!(" └{}", "─".repeat(dashes_before)), border_style_ann),
                    Span::styled(time_with_padding, Style::default().fg(t.ui.text_muted)),
                    Span::styled("─┘", border_style_ann),
                ]));
            }
        }

        let ann_para = Paragraph::new(ann_lines).style(Style::default().bg(bg));
        frame.render_widget(ann_para, overlay_area);

        annotation_rects.push((annotation.id, overlay_area));
    }
}

/// Render a single overlay slot (saved annotation or editor) at a given position.
/// Append the resulting rect to `annotation_rects` if the slot is a saved annotation.
#[allow(clippy::too_many_arguments)]
fn render_overlay_slot(
    frame: &mut Frame,
    line_pos: usize,
    slot: &OverlaySlot,
    content_x: u16,
    content_start_y: u16,
    content_width: u16,
    max_area: Rect,
    bg: Color,
    t: &crate::command::diff::theme::Theme,
    suppress_gutter: bool,
    annotation_rects: &mut Vec<(u64, Rect)>,
    editor_rect: &mut Option<Rect>,
) {
    match slot {
        OverlaySlot::Saved(a) => render_annotation_overlays(
            frame,
            &[(line_pos, a)],
            content_x,
            content_start_y,
            content_width,
            max_area,
            bg,
            t,
            suppress_gutter,
            annotation_rects,
        ),
        OverlaySlot::Editor(editor) => {
            let screen_y = content_start_y + line_pos as u16;
            if screen_y >= max_area.y + max_area.height {
                return;
            }
            let available = (max_area.y + max_area.height).saturating_sub(screen_y) as usize;
            if available == 0 {
                return;
            }
            let height = editor.desired_height().min(available) as u16;
            let area = Rect::new(content_x, screen_y, content_width, height);
            editor.render_inline(frame, area, t.ui.highlight, bg, !suppress_gutter);
            *editor_rect = Some(area);
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Returns `(content_row_offset, annotation_overlay_gaps)`.
/// - `content_row_offset`: sticky context lines used for mouse coordinate mapping.
/// - `annotation_overlay_gaps`: list of `(content_line_after, gap_height)` pairs describing
///   wrapped continuations and inline annotation gaps within the content area.
pub fn render_diff<'a>(
    frame: &mut Frame,
    diff: &FileDiff,
    _file_diffs: &[FileDiff],
    trees: &TreeCache,
    sidebar_items: &[SidebarItem],
    sidebar_visible: &[usize],
    collapsed_dirs: &HashSet<String>,
    current_file: usize,
    viewport: &mut DiffViewport,
    overview: &mut DiffOverview,
    h_scroll: u16,
    watching: bool,
    show_sidebar: bool,
    focused_panel: FocusedPanel,
    sidebar_selected: usize,
    sidebar_scroll: usize,
    sidebar_h_scroll: u16,
    settings: &DiffViewSettings,
    hunk_count: usize,
    diff_fullscreen: DiffFullscreen,
    search_state: &SearchState,
    commit_ref: &str,
    pr_info: Option<&PrInfo>,
    focused_hunk: Option<usize>,
    hunks: &[usize],
    stacked_mode: bool,
    stacked_commit: Option<&StackedCommitInfo>,
    stacked_index: usize,
    stacked_total: usize,
    side_by_side: &[DiffLine],
    vcs_name: &str,
    annotations: impl Iterator<Item = &'a Annotation>,
    selection: &Selection,
    old_highlighter: &FileHighlighter,
    new_highlighter: &FileHighlighter,
    total_added: usize,
    total_removed: usize,
    editor: Option<&AnnotationEditor>,
    editor_focused: bool,
    attach: Attach<'_>,
) -> (usize, Vec<(usize, usize)>, Vec<(u64, Rect)>, Option<Rect>) {
    let area = frame.area();
    let t = theme::get();
    let bg = t.ui.bg;
    let h_scroll = if settings.wrap { 0 } else { h_scroll };

    // Layout: header (if stacked) + main content + footer
    let (content_area, footer_area) = if stacked_mode {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // Header
                Constraint::Min(0),    // Main content
                Constraint::Length(1), // Footer
            ])
            .split(area);

        // Render stacked header
        render_stacked_header(
            frame,
            chunks[0],
            stacked_commit,
            stacked_index,
            stacked_total,
            vcs_name,
        );

        (chunks[1], chunks[2])
    } else {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1)])
            .split(area);
        (chunks[0], chunks[1])
    };

    let main_area = if show_sidebar {
        let sidebar_width = (area.width / 4).clamp(20, 35);
        let main_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(sidebar_width), Constraint::Min(0)])
            .split(content_area);

        render_sidebar(
            frame,
            main_chunks[0],
            sidebar_items,
            sidebar_visible,
            collapsed_dirs,
            current_file,
            sidebar_selected,
            sidebar_scroll,
            sidebar_h_scroll,
            focused_panel == FocusedPanel::Sidebar,
            _file_diffs.len(),
            total_added,
            total_removed,
        );

        main_chunks[1]
    } else {
        content_area
    };

    let border_color = if focused_panel == FocusedPanel::DiffView {
        t.ui.border_focused
    } else {
        t.ui.border_unfocused
    };
    let border_style = Style::default().fg(border_color);

    // Handle binary files - show a message instead of trying to diff
    if diff.is_binary {
        let message = Line::from(vec![Span::styled(
            "Binary file - not displayed",
            Style::default().fg(t.ui.text_muted),
        )]);
        let para = Paragraph::new(vec![message])
            .alignment(ratatui::layout::Alignment::Center)
            .block(
                Block::default()
                    .title(Line::styled(format!(" {} ", diff.filename), border_style))
                    .borders(Borders::ALL)
                    .border_style(border_style),
            );
        frame.render_widget(para, main_area);

        render_footer(
            frame,
            footer_area,
            FooterData {
                filename: &diff.filename,
                commit_ref,
                pr_info,
                watching,
                attach,
                line_stats_added: 0,
                line_stats_removed: 0,
                hunk_count: 0,
                focused_hunk: None,
                search_state,
                area_width: area.width,
            },
        );
        return (0, Vec::new(), Vec::new(), None);
    }

    let visible_height = main_area.height.saturating_sub(2) as usize;
    overview.update(side_by_side, visible_height);

    let is_new_file = diff.old_content.is_empty() && !diff.new_content.is_empty();
    let is_deleted_file = !diff.old_content.is_empty() && diff.new_content.is_empty();

    // Track inline annotation overlay gaps for mouse coordinate mapping
    let mut overlay_gaps: Vec<(usize, usize)> = Vec::new();
    // Track rendered annotation screen rects for click hit-testing
    let mut annotation_rects: Vec<(u64, Rect)> = Vec::new();
    // Tracks the screen rect of the inline editor, when one is rendered this frame.
    let mut editor_rect: Option<Rect> = None;

    let focused_range = focused_hunk
        .and_then(|i| {
            let start = *hunks.get(i)?;
            Some(start..hunks.get(i + 1).copied().unwrap_or(side_by_side.len()))
        })
        .unwrap_or(0..0);
    let in_focused_hunk = |line: usize, change: ChangeType| {
        focused_range.contains(&line) && !matches!(change, ChangeType::Equal)
    };

    let (old_area, new_area) = match diff_fullscreen {
        _ if is_new_file => (None, Some(main_area)),
        _ if is_deleted_file => (Some(main_area), None),
        DiffFullscreen::OldOnly => (Some(main_area), None),
        DiffFullscreen::NewOnly => (None, Some(main_area)),
        DiffFullscreen::None => {
            let panels =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .split(main_area);
            (Some(panels[0]), Some(panels[1]))
        }
    };
    let overlay_area = |panel| {
        let area = if panel == DiffPanelFocus::Old {
            old_area
        } else {
            new_area
        };
        area.unwrap_or(main_area).inner(Margin::new(1, 1))
    };
    let editor_layout = editor
        .filter(|e| e.filename == diff.filename)
        .map(|e| e.layout(overlay_area(e.target.panel), editor_focused));
    let line_slots = build_line_slots(annotations, editor_layout);
    let ann_index_ranges = compute_target_index_ranges(&line_slots, side_by_side);

    let old_row_target_width = old_area
        .map(|area| area.width.saturating_sub(2) as usize + h_scroll as usize)
        .unwrap_or(0);
    let new_row_target_width = new_area
        .map(|area| {
            let borders = if old_area.is_some() { 1 } else { 2 };
            area.width.saturating_sub(borders) as usize + h_scroll as usize
        })
        .unwrap_or(0);
    let row_height = |idx: usize| {
        let line = &side_by_side[idx];
        let code_height = if settings.wrap {
            wrapped_height(&line.old_line, old_row_target_width, true).max(wrapped_height(
                &line.new_line,
                new_row_target_width,
                old_area.is_none(),
            ))
        } else {
            1
        };
        code_height
            + line_slots
                .iter()
                .filter(|s| s.follows(line))
                .map(OverlaySlot::height)
                .sum::<usize>()
    };
    let contexts = |top| {
        let old = compute_context_lines(
            &diff.old_content,
            &diff.filename,
            &trees.old_file_trees,
            top,
            &settings.context,
            settings.tab_width,
        );
        let new = compute_context_lines(
            &diff.new_content,
            &diff.filename,
            &trees.new_file_trees,
            top,
            &settings.context,
            settings.tab_width,
        );
        let count = old
            .len()
            .max(new.len())
            .min(visible_height.saturating_sub(1));
        (old, new, count)
    };
    let mut context = contexts(viewport.top);
    if editor.is_none() {
        // Crossing a scope boundary can add sticky rows. Refit only when the
        // available space shrinks so a cursor jump is visible in the same frame.
        loop {
            let previous_top = viewport.top;
            let reserved = context.2;
            viewport.fit(
                side_by_side.len(),
                visible_height.saturating_sub(reserved),
                row_height,
            );
            if viewport.top == previous_top {
                break;
            }
            context = contexts(viewport.top);
            if context.2 <= reserved {
                break;
            }
        }
    }
    let (old_context, new_context, context_count) = context;
    let scroll_usize = viewport.top;
    let content_height = visible_height.saturating_sub(context_count);
    let visible_lines = &side_by_side[scroll_usize.min(side_by_side.len())
        ..(scroll_usize + content_height).min(side_by_side.len())];
    let cursor =
        (focused_panel == FocusedPanel::DiffView && editor.is_none()).then_some(viewport.cursor);

    if is_new_file {
        let mut new_lines: Vec<Line> = Vec::new();
        let mut slot_overlays: Vec<(usize, &OverlaySlot)> = Vec::new();

        if settings.context.enabled && context_count > 0 {
            render_context_lines(
                &new_context,
                context_count,
                &mut new_lines,
                &diff.filename,
                new_highlighter,
                settings.tab_width,
            );
        }

        for (i, diff_line) in visible_lines.iter().enumerate() {
            let line_idx = scroll_usize + i;
            let new_selection_range =
                get_selection_range_for_line(line_idx, DiffPanelFocus::New, selection);
            let in_annotation = is_in_ann_range(line_idx, None, &ann_index_ranges);
            let new_line_selected =
                new_selection_range.map_or(false, |(s, e)| s == 0 && e == usize::MAX);

            if let Some((num, text)) = &diff_line.new_line {
                let mut spans = vec![annotation_indicator(in_annotation, new_line_selected)];
                spans.extend(line_number_span(
                    Some(*num),
                    in_focused_hunk(line_idx, diff_line.change_type),
                    t.diff.added_gutter_fg,
                    t.diff.added_gutter_bg,
                    new_line_selected,
                ));
                let matches = search_state.get_matches_for_line(line_idx, MatchPanel::New);
                let line_bg = t.diff.added_bg;
                let content_spans = apply_search_highlight(
                    text,
                    &diff.filename,
                    Some(line_bg),
                    &matches,
                    Some(new_highlighter),
                    Some(*num),
                    settings.tab_width,
                );
                let content_spans =
                    apply_selection_to_spans(content_spans, new_selection_range, line_bg);
                let start = new_lines.len();
                push_wrapped_diff_line(
                    &mut new_lines,
                    spans,
                    content_spans,
                    new_row_target_width,
                    line_bg,
                    settings.wrap,
                    cursor == Some(line_idx),
                );
                if new_lines.len() > start + 1 {
                    overlay_gaps.push((i, new_lines.len() - start - 1));
                }
            }

            for slot in line_slots.iter().filter(|s| s.follows(diff_line)) {
                let height = slot.height();
                overlay_gaps.push((i, height));
                slot_overlays.push((new_lines.len(), slot));
                new_lines.resize_with(new_lines.len() + height, Line::default);
            }
        }

        let new_para = Paragraph::new(new_lines).scroll((0, h_scroll)).block(
            Block::default()
                .title(Line::styled(" [2] New File ", border_style))
                .borders(Borders::ALL)
                .border_style(border_style),
        );
        frame.render_widget(new_para, main_area);

        let viewport = main_area.inner(Margin::new(1, 1));
        keep_editor_visible(&mut slot_overlays, &line_slots, visible_height);
        for &(line_pos, slot) in &slot_overlays {
            render_overlay_slot(
                frame,
                line_pos,
                slot,
                viewport.x,
                viewport.y,
                viewport.width,
                viewport,
                bg,
                t,
                false,
                &mut annotation_rects,
                &mut editor_rect,
            );
        }
    } else if is_deleted_file {
        let mut old_lines: Vec<Line> = Vec::new();
        let mut slot_overlays: Vec<(usize, &OverlaySlot)> = Vec::new();

        if settings.context.enabled && context_count > 0 {
            render_context_lines(
                &old_context,
                context_count,
                &mut old_lines,
                &diff.filename,
                old_highlighter,
                settings.tab_width,
            );
        }

        for (i, diff_line) in visible_lines.iter().enumerate() {
            let line_idx = scroll_usize + i;
            let old_selection_range =
                get_selection_range_for_line(line_idx, DiffPanelFocus::Old, selection);
            let in_annotation = is_in_ann_range(line_idx, None, &ann_index_ranges);
            let old_line_selected =
                old_selection_range.map_or(false, |(s, e)| s == 0 && e == usize::MAX);

            if let Some((num, text)) = &diff_line.old_line {
                let mut spans = vec![annotation_indicator(in_annotation, old_line_selected)];
                spans.extend(line_number_span(
                    Some(*num),
                    in_focused_hunk(line_idx, diff_line.change_type),
                    t.diff.deleted_gutter_fg,
                    t.diff.deleted_gutter_bg,
                    old_line_selected,
                ));
                let matches = search_state.get_matches_for_line(line_idx, MatchPanel::Old);
                let line_bg = t.diff.deleted_bg;
                let content_spans = apply_search_highlight(
                    text,
                    &diff.filename,
                    Some(line_bg),
                    &matches,
                    Some(old_highlighter),
                    Some(*num),
                    settings.tab_width,
                );
                let content_spans =
                    apply_selection_to_spans(content_spans, old_selection_range, line_bg);
                let start = old_lines.len();
                push_wrapped_diff_line(
                    &mut old_lines,
                    spans,
                    content_spans,
                    old_row_target_width,
                    line_bg,
                    settings.wrap,
                    cursor == Some(line_idx),
                );
                if old_lines.len() > start + 1 {
                    overlay_gaps.push((i, old_lines.len() - start - 1));
                }
            }

            for slot in line_slots.iter().filter(|s| s.follows(diff_line)) {
                let height = slot.height();
                overlay_gaps.push((i, height));
                slot_overlays.push((old_lines.len(), slot));
                old_lines.resize_with(old_lines.len() + height, Line::default);
            }
        }

        let old_para = Paragraph::new(old_lines).scroll((0, h_scroll)).block(
            Block::default()
                .title(Line::styled(" [2] Deleted File ", border_style))
                .borders(Borders::ALL)
                .border_style(border_style),
        );
        frame.render_widget(old_para, main_area);

        // Render overlay slots (saved annotations + active editor)
        let content_x = main_area.x + 1;
        let content_start_y = main_area.y + 1;
        let content_width = main_area.width.saturating_sub(2);
        keep_editor_visible(&mut slot_overlays, &line_slots, visible_height);
        for &(line_pos, slot) in &slot_overlays {
            render_overlay_slot(
                frame,
                line_pos,
                slot,
                content_x,
                content_start_y,
                content_width,
                main_area,
                bg,
                t,
                false,
                &mut annotation_rects,
                &mut editor_rect,
            );
        }
    } else {
        let mut old_lines: Vec<Line> = Vec::new();
        let mut new_lines: Vec<Line> = Vec::new();
        let mut slot_overlays: Vec<(usize, &OverlaySlot)> = Vec::new();

        if settings.context.enabled && context_count > 0 {
            if old_area.is_some() {
                render_context_lines(
                    &old_context,
                    context_count,
                    &mut old_lines,
                    &diff.filename,
                    old_highlighter,
                    settings.tab_width,
                );
            }
            if new_area.is_some() {
                render_context_lines(
                    &new_context,
                    context_count,
                    &mut new_lines,
                    &diff.filename,
                    new_highlighter,
                    settings.tab_width,
                );
            }
        }

        // Track rendered rows for new-panel border annotation markers (paragraph-relative)
        let mut border_marker_rows: Vec<usize> = Vec::new();
        let mut rendered_row = context_count;

        for (i, diff_line) in visible_lines.iter().enumerate() {
            let line_idx = scroll_usize + i;
            let focused = in_focused_hunk(line_idx, diff_line.change_type);
            let style = DiffLineStyle::for_change_type(diff_line.change_type, bg, t);

            let old_selection_range =
                get_selection_range_for_line(line_idx, DiffPanelFocus::Old, selection);
            let new_selection_range =
                get_selection_range_for_line(line_idx, DiffPanelFocus::New, selection);

            let old_in_annotation =
                is_in_ann_range(line_idx, Some(DiffPanelFocus::Old), &ann_index_ranges);
            let new_in_annotation =
                is_in_ann_range(line_idx, Some(DiffPanelFocus::New), &ann_index_ranges);

            if new_in_annotation {
                border_marker_rows.push(rendered_row);
            }

            let old_line_selected =
                old_selection_range.map_or(false, |(s, e)| s == 0 && e == usize::MAX);
            let new_line_selected =
                new_selection_range.map_or(false, |(s, e)| s == 0 && e == usize::MAX);
            let old_start_len = old_lines.len();
            let new_start_len = new_lines.len();

            if old_area.is_some() {
                let mut old_spans = vec![annotation_indicator(old_in_annotation, old_line_selected)];
                old_spans.extend(line_number_span(
                    diff_line.line_number(DiffPanelFocus::Old),
                    focused,
                    style.old_gutter_fg.unwrap_or(t.ui.line_number),
                    style.old_gutter_bg.unwrap_or(Color::Reset),
                    old_line_selected,
                ));
                let mut old_line_pushed = false;
                match &diff_line.old_line {
                    Some((num, _text)) => {
                        let matches = search_state.get_matches_for_line(line_idx, MatchPanel::Old);

                        // Use word-level rendering for modified lines if segments are available
                        let content_spans = if matches!(diff_line.change_type, ChangeType::Modified)
                        {
                            if let Some(ref segments) = diff_line.old_segments {
                                let emphasis_ranges = segments_to_emphasis_ranges(segments);
                                apply_word_emphasis_highlight(
                                    _text,
                                    &diff.filename,
                                    style.old_bg,
                                    t.diff.deleted_word_bg,
                                    &emphasis_ranges,
                                    &matches,
                                    Some(old_highlighter),
                                    Some(*num),
                                    settings.tab_width,
                                )
                            } else {
                                apply_search_highlight(
                                    _text,
                                    &diff.filename,
                                    style.old_bg,
                                    &matches,
                                    Some(old_highlighter),
                                    Some(*num),
                                    settings.tab_width,
                                )
                            }
                        } else {
                            apply_search_highlight(
                                _text,
                                &diff.filename,
                                style.old_bg,
                                &matches,
                                Some(old_highlighter),
                                Some(*num),
                                settings.tab_width,
                            )
                        };
                        // Apply selection highlighting
                        let content_spans = apply_selection_to_spans(
                            content_spans,
                            old_selection_range,
                            style.old_bg.unwrap_or(bg),
                        );
                        push_wrapped_diff_line(
                            &mut old_lines,
                            old_spans.clone(),
                            content_spans,
                            old_row_target_width,
                            style.old_bg.unwrap_or(bg),
                            settings.wrap,
                            cursor == Some(line_idx),
                        );
                        old_line_pushed = true;
                    }
                    None => {
                        // Fill the remaining width with stripes, including the horizontal overscroll.
                        let current_len: usize =
                            old_spans.iter().map(|s| s.content.chars().count()).sum();
                        let stripe_width = old_row_target_width.saturating_sub(current_len);
                        old_spans.push(Span::styled(
                            generate_stripe_pattern(stripe_width),
                            Style::default().fg(t.diff.empty_placeholder_fg),
                        ));
                    }
                }
                if !old_line_pushed {
                    let old_spans =
                        pad_line_bg(old_spans, old_row_target_width, style.old_bg.unwrap_or(bg));
                    old_lines.push(Line::from(old_spans));
                }
            }

            if new_area.is_some() {
                let mut new_spans: Vec<Span> = Vec::new();
                if old_area.is_none() {
                    new_spans.push(annotation_indicator(new_in_annotation, new_line_selected));
                }
                new_spans.extend(line_number_span(
                    diff_line.line_number(DiffPanelFocus::New),
                    focused,
                    style.new_gutter_fg.unwrap_or(t.ui.line_number),
                    style.new_gutter_bg.unwrap_or(Color::Reset),
                    new_line_selected,
                ));
                let mut new_line_pushed = false;
                match &diff_line.new_line {
                    Some((num, _text)) => {
                        let matches = search_state.get_matches_for_line(line_idx, MatchPanel::New);

                        // Use word-level rendering for modified lines if segments are available
                        let content_spans = if matches!(diff_line.change_type, ChangeType::Modified)
                        {
                            if let Some(ref segments) = diff_line.new_segments {
                                let emphasis_ranges = segments_to_emphasis_ranges(segments);
                                apply_word_emphasis_highlight(
                                    _text,
                                    &diff.filename,
                                    style.new_bg,
                                    t.diff.added_word_bg,
                                    &emphasis_ranges,
                                    &matches,
                                    Some(new_highlighter),
                                    Some(*num),
                                    settings.tab_width,
                                )
                            } else {
                                apply_search_highlight(
                                    _text,
                                    &diff.filename,
                                    style.new_bg,
                                    &matches,
                                    Some(new_highlighter),
                                    Some(*num),
                                    settings.tab_width,
                                )
                            }
                        } else {
                            apply_search_highlight(
                                _text,
                                &diff.filename,
                                style.new_bg,
                                &matches,
                                Some(new_highlighter),
                                Some(*num),
                                settings.tab_width,
                            )
                        };
                        // Apply selection highlighting
                        let content_spans = apply_selection_to_spans(
                            content_spans,
                            new_selection_range,
                            style.new_bg.unwrap_or(bg),
                        );
                        push_wrapped_diff_line(
                            &mut new_lines,
                            new_spans.clone(),
                            content_spans,
                            new_row_target_width,
                            style.new_bg.unwrap_or(bg),
                            settings.wrap,
                            cursor == Some(line_idx),
                        );
                        new_line_pushed = true;
                    }
                    None => {
                        // Fill the remaining width with stripes, including the horizontal overscroll.
                        let current_len: usize =
                            new_spans.iter().map(|s| s.content.chars().count()).sum();
                        let stripe_width = new_row_target_width.saturating_sub(current_len);
                        new_spans.push(Span::styled(
                            generate_stripe_pattern(stripe_width),
                            Style::default().fg(t.diff.empty_placeholder_fg),
                        ));
                    }
                }
                if !new_line_pushed {
                    let new_spans =
                        pad_line_bg(new_spans, new_row_target_width, style.new_bg.unwrap_or(bg));
                    new_lines.push(Line::from(new_spans));
                }
            }

            let old_row_count = old_lines.len().saturating_sub(old_start_len);
            let new_row_count = new_lines.len().saturating_sub(new_start_len);
            let row_count = old_row_count.max(new_row_count);
            rendered_row += row_count;
            if row_count > 1 {
                overlay_gaps.push((i, row_count - 1));
            }
            if old_area.is_some() {
                for _ in old_row_count..row_count {
                    old_lines.push(blank_diff_line(
                        old_row_target_width,
                        style.old_bg.unwrap_or(bg),
                    ));
                }
            }
            if new_area.is_some() {
                for _ in new_row_count..row_count {
                    new_lines.push(blank_diff_line(
                        new_row_target_width,
                        style.new_bg.unwrap_or(bg),
                    ));
                }
            }

            for slot in line_slots.iter().filter(|s| s.follows(diff_line)) {
                let height = slot.height();
                overlay_gaps.push((i, height));
                slot_overlays.push((rendered_row, slot));
                rendered_row += height;
                if old_area.is_some() {
                    old_lines.resize_with(rendered_row, Line::default);
                }
                if new_area.is_some() {
                    new_lines.resize_with(rendered_row, Line::default);
                }
            }
        }

        if let Some(area) = old_area {
            let old_para = Paragraph::new(old_lines)
                .style(Style::default().bg(bg))
                .scroll((0, h_scroll))
                .block(
                    Block::default()
                        .title(Line::styled(" [2] Old ", border_style))
                        .borders(Borders::ALL)
                        .border_style(border_style),
                );
            frame.render_widget(old_para, area);
        }

        if let Some(area) = new_area {
            // When both panels are shown, new panel has no left border to share with old panel
            let new_borders = if old_area.is_some() {
                Borders::TOP | Borders::RIGHT | Borders::BOTTOM
            } else {
                Borders::ALL
            };
            let new_para = Paragraph::new(new_lines)
                .style(Style::default().bg(bg))
                .scroll((0, h_scroll))
                .block(
                    Block::default()
                        .title(Line::styled(" New ", border_style))
                        .borders(new_borders)
                        .style(Style::default().bg(bg))
                        .border_style(border_style),
                );
            frame.render_widget(new_para, area);
        }

        // Render annotation gutter markers on the shared border for new panel annotations
        if let (Some(old_a), Some(_)) = (old_area, new_area) {
            let border_x = old_a.x + old_a.width - 1; // Right border of old panel
            let content_start = old_a.y + 1; // After top border of block
            let buf = frame.buffer_mut();

            for &para_row in &border_marker_rows {
                let screen_row = content_start + para_row as u16;
                if screen_row < old_a.y + old_a.height - 1 {
                    if let Some(cell) =
                        buf.cell_mut(ratatui::layout::Position::new(border_x, screen_row))
                    {
                        cell.set_fg(t.ui.highlight);
                        cell.set_char('▎');
                    }
                }
            }
        }

        let is_side_by_side = old_area.is_some() && new_area.is_some();
        keep_editor_visible(&mut slot_overlays, &line_slots, visible_height);
        for &(line_pos, slot) in &slot_overlays {
            let is_new = slot.target().panel != DiffPanelFocus::Old;
            let area = overlay_area(slot.target().panel);
            render_overlay_slot(
                frame,
                line_pos,
                slot,
                area.x,
                area.y,
                area.width,
                main_area,
                bg,
                t,
                is_new && is_side_by_side,
                &mut annotation_rects,
                &mut editor_rect,
            );
        }

        // Extend border markers through new-panel slot overlay rows on the shared border
        if let (Some(old_a), Some(_)) = (old_area, new_area) {
            let border_x = old_a.x + old_a.width - 1;
            let content_start = old_a.y + 1;
            let buf = frame.buffer_mut();

            for &(line_pos, slot) in &slot_overlays {
                if slot.target().panel == DiffPanelFocus::Old {
                    continue;
                }
                for row in line_pos..(line_pos + slot.height()).min(visible_height) {
                    if let Some(cell) = buf.cell_mut((border_x, content_start + row as u16)) {
                        cell.set_fg(t.ui.highlight);
                        cell.set_char('▎');
                    }
                }
            }
        }
    }

    // Draw the tracks after the panels so scrolling never moves the change marks.
    if show_sidebar {
        let junction_x = main_area.x;
        let top_y = main_area.y;
        let bottom_y = main_area.y + main_area.height.saturating_sub(1);
        let buf = frame.buffer_mut();
        let mut rows = content_height;
        // An editor pinned to the bottom can cover rows before its actual anchor.
        if let Some(rect) = editor_rect.filter(|rect| rect.bottom() == bottom_y) {
            rows = rows.saturating_sub(rect.height as usize);
        }
        for &(after, extra) in &overlay_gaps {
            if after >= rows {
                break;
            }
            rows = rows.saturating_sub(extra).max(after + 1);
        }
        render_overview(buf, main_area, overview, scroll_usize..scroll_usize + rows);
        if let Some(cell) = buf.cell_mut(ratatui::layout::Position::new(junction_x, top_y)) {
            cell.set_char('┬');
            cell.set_fg(border_color);
        }
        if bottom_y > top_y {
            if let Some(cell) = buf.cell_mut(ratatui::layout::Position::new(junction_x, bottom_y)) {
                cell.set_char('┴');
                cell.set_fg(border_color);
            }
        }
    }

    render_footer(
        frame,
        footer_area,
        FooterData {
            filename: &diff.filename,
            commit_ref,
            pr_info,
            watching,
            attach,
            line_stats_added: overview.added,
            line_stats_removed: overview.removed,
            hunk_count,
            focused_hunk,
            search_state,
            area_width: area.width,
        },
    );

    (context_count, overlay_gaps, annotation_rects, editor_rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::diff::opencode::Session;
    use crate::command::diff::state::CursorLine;
    use crate::command::diff::{diff_algo::compute_side_by_side, types::FileStatus};
    use ratatui::backend::TestBackend;

    #[test]
    fn empty_state_keeps_attach_visible_on_narrow_screens() {
        let session = Session {
            id: "session_123456789".into(),
            title: Some("缓存更新".into()),
        };
        for width in [9, 24, 80] {
            for session in [None, Some(&session)] {
                let mut terminal = Terminal::new(TestBackend::new(width, 4)).unwrap();
                let attach = Attach {
                    session,
                    active: Some(false),
                };
                let frame = terminal
                    .draw(|frame| render_empty_state(frame, true, attach))
                    .unwrap();
                let bottom: String = frame.buffer.content[3 * width as usize..]
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(bottom.contains(if session.is_some() { "○" } else { "None" }));
                if session.is_some() && width >= 24 {
                    assert!(bottom.contains("[23456789]"));
                }
                assert_eq!(frame.buffer[(width - 1, 3)].symbol(), "┘");
            }
        }
    }

    #[test]
    fn overview_tracks_visible_rows_without_moving_the_change_marks() {
        let long = "x".repeat(55);
        let diff = FileDiff {
            filename: "sample.txt".into(),
            old_content: format!("{long}\nb\nc\ndeleted\nd\ne\nf\ng\nh\nold\ni\nj\nk\nl\n"),
            new_content: format!("{long}\nadded\nb\nc\nd\ne\nf\ng\nh\nnew\ni\nj\nk\nl\ntail\n"),
            status: FileStatus::Modified,
            is_binary: false,
        };
        let rows = compute_side_by_side(&diff.old_content, &diff.new_content, 4);
        let old = FileHighlighter::new(&diff.old_content, &diff.filename);
        let new = FileHighlighter::new(&diff.new_content, &diff.filename);
        let editor = AnnotationEditor::new(
            diff.filename.clone(),
            AnnotationTarget {
                panel: DiffPanelFocus::New,
                start_line: 2,
                end_line: 2,
                cursor: CursorLine::New(2),
            },
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 11)).unwrap();
        let mut overview = DiffOverview::default();
        let ui = &theme::get().ui;
        let dim = ui.border_unfocused;
        let marks = [
            ui.status_added, dim, ui.status_deleted, dim, dim, ui.status_modified, dim,
            ui.status_added,
        ];
        // Sixteen aligned rows on eight screen rows. The first line wraps to three.
        for (top, wrap, editor, scope) in [
            (0, false, None, 0..4),
            (1, false, None, 1..5),
            (0, true, None, 0..3),
            (0, false, Some(&editor), 0..1),
            (8, true, None, 4..8),
        ] {
            let mut viewport = DiffViewport::new(0);
            viewport.scroll_by(top, rows.len());
            let settings = DiffViewSettings {
                wrap,
                ..Default::default()
            };
            let frame = terminal
                .draw(|frame| {
                    render_diff(
                        frame, &diff, &[], &TreeCache::default(), &[], &[], &HashSet::new(),
                        0, &mut viewport, &mut overview, 0, false, true, FocusedPanel::DiffView,
                        0, 0, 0, &settings, 4, DiffFullscreen::None, &SearchState::default(),
                        "HEAD", None, None, &[], false, None, 0, 0, &rows, "git",
                        std::iter::empty(), &Selection::default(), &old, &new, 3, 2,
                        editor, editor.is_some(), Attach::default(),
                    );
                })
                .unwrap();
            assert_eq!(frame.buffer[(20, 0)].symbol(), "┬");
            assert_eq!(frame.buffer[(20, 9)].symbol(), "┴");
            for (i, change) in marks.iter().enumerate() {
                let y = i as u16 + 1;
                let position = if scope.contains(&i) {
                    ui.border_focused
                } else {
                    dim
                };
                assert_eq!(frame.buffer[(19, y)].symbol(), "▎");
                assert_eq!(frame.buffer[(20, y)].symbol(), "▎");
                assert_eq!(
                    frame.buffer[(19, y)].fg, position,
                    "top={top}, wrap={wrap}, y={y}"
                );
                assert_eq!(frame.buffer[(20, y)].fg, *change);
            }
        }
        assert_eq!((overview.added, overview.removed), (3, 2));
    }

    #[test]
    fn hunk_gutters_and_cursor_follow_aligned_rows_even_after_scrolling() {
        use crate::command::diff::diff_algo::find_hunk_starts;

        let settings = DiffViewSettings::default();
        for (old, new, status, focus, start, panels) in [
            ("", "one\ntwo\n", FileStatus::Added, 0, 0, 1),
            ("one\ntwo\n", "", FileStatus::Deleted, 0, 0, 1),
            (
                "was\nsame\nbefore\ntail\n",
                "now\nsame\nafter\nextra\ntail\n",
                FileStatus::Modified, 1, 2, 2,
            ),
            (
                "was\nsame\nbefore\nextra\ntail\n",
                "now\nsame\nafter\ntail\n",
                FileStatus::Modified, 1, 2, 2,
            ),
        ] {
            let diff = FileDiff {
                filename: "sample.txt".into(),
                old_content: old.into(),
                new_content: new.into(),
                status,
                is_binary: false,
            };
            let rows = compute_side_by_side(old, new, settings.tab_width);
            let hunks = find_hunk_starts(&rows);
            let old_hl = FileHighlighter::new(old, &diff.filename);
            let new_hl = FileHighlighter::new(new, &diff.filename);
            for scroll in [0, start + 1] {
                let height = if scroll == 0 { 12 } else { 4 };
                let mut terminal = Terminal::new(TestBackend::new(80, height)).unwrap();
                let mut viewport = DiffViewport::new(scroll);
                let frame = terminal
                    .draw(|frame| {
                        render_diff(
                            frame, &diff, &[], &TreeCache::default(), &[], &[], &HashSet::new(),
                            0, &mut viewport, &mut DiffOverview::default(), 0, false, false,
                            FocusedPanel::DiffView,
                            0, 0, 0, &settings, hunks.len(), DiffFullscreen::None,
                            &SearchState::default(), "HEAD", None, Some(focus), &hunks, false,
                            None, 0, 0, &rows, "git", std::iter::empty(), &Selection::default(),
                            &old_hl, &new_hl, 0, 0, None, false, Attach::default(),
                        );
                    })
                    .unwrap();
                assert_eq!(viewport.top, scroll);
                let rendered_rows = frame
                    .buffer
                    .content
                    .chunks(80)
                    .skip(1)
                    .take(height as usize - 3);
                for (idx, cells) in (scroll..rows.len()).zip(rendered_rows) {
                    let highlighted = cells
                        .iter()
                        .filter(|c| c.bg == theme::get().ui.selection_bg)
                        .count();
                    let active = (start..start + 2).contains(&idx);
                    assert_eq!(highlighted, if active { panels * 5 } else { 0 });
                    assert_eq!(cells[6].symbol(), " ");
                    if panels == 2 {
                        assert_eq!(cells[44].symbol(), " ");
                    }
                    let cursor_at = |x: usize| cells[x].modifier.contains(Modifier::UNDERLINED);
                    if panels == 2 {
                        assert_eq!(cursor_at(7), idx == scroll && rows[idx].old_line.is_some());
                        assert_eq!(cursor_at(45), idx == scroll && rows[idx].new_line.is_some());
                    } else {
                        assert_eq!(cursor_at(7), idx == scroll);
                    }
                }
            }
        }
    }

    #[test]
    fn added_file_editor_fits_even_when_the_hunk_ends_offscreen() {
        let diff = FileDiff {
            filename: "added.txt".into(),
            old_content: String::new(),
            new_content: "added\n".repeat(200),
            status: FileStatus::Added,
            is_binary: false,
        };
        let settings = DiffViewSettings::default();
        let rows = compute_side_by_side("", &diff.new_content, settings.tab_width);
        let old = FileHighlighter::new("", &diff.filename);
        let new = FileHighlighter::new(&diff.new_content, &diff.filename);
        let mut terminal = Terminal::new(TestBackend::new(80, 18)).unwrap();
        // Room below the anchor, a partially clipped box, and an offscreen anchor.
        for (end_line, expected_y) in [(2, 3), (14, 10), (200, 10)] {
            let editor = AnnotationEditor::new(
                diff.filename.clone(),
                AnnotationTarget {
                    panel: DiffPanelFocus::New,
                    start_line: 1,
                    end_line,
                    cursor: CursorLine::New(1),
                },
            );
            terminal
                .draw(|frame| {
                    let (_, _, _, rect) = render_diff(
                        frame, &diff, &[], &TreeCache::default(), &[], &[], &HashSet::new(),
                        0, &mut DiffViewport::new(0), &mut DiffOverview::default(), 0, false,
                        false, FocusedPanel::DiffView,
                        0, 0, 0,
                        &settings, 1, DiffFullscreen::None, &SearchState::default(), "HEAD", None,
                        Some(0), &[0], false, None, 0, 0, &rows, "git", std::iter::empty(),
                        &Selection::default(), &old, &new, 200, 0, Some(&editor), true,
                        Attach::default(),
                    );
                    assert_eq!(rect, Some(Rect::new(1, expected_y, 78, 6)));
                })
                .unwrap();
            terminal
                .backend_mut()
                .assert_cursor_position((4, expected_y + 1));
        }
    }
}
