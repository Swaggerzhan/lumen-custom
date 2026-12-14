use std::collections::HashSet;

use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Paragraph},
};

use crate::command::diff::theme;
use crate::command::diff::types::{FileStatus, SidebarItem};

#[allow(clippy::too_many_arguments)]
pub fn render_sidebar(
    frame: &mut Frame,
    area: Rect,
    sidebar_items: &[SidebarItem],
    sidebar_visible: &[usize],
    collapsed_dirs: &HashSet<String>,
    current_file: usize,
    sidebar_selected: usize,
    sidebar_scroll: usize,
    sidebar_h_scroll: u16,
    is_focused: bool,
    total_files: usize,
    total_added: usize,
    total_removed: usize,
) {
    let t = theme::get();
    let bg = t.ui.bg;
    let visible_height = area.height.saturating_sub(2) as usize;
    let lines: Vec<Line> = sidebar_visible
        .iter()
        .enumerate()
        .map(|(i, item_idx)| {
            let item = &sidebar_items[*item_idx];
            let (prefix, status_symbol, status_color, name, is_current_file) = match item {
                SidebarItem::Directory {
                    name, path, depth, ..
                } => {
                    let indent = "  ".repeat(*depth);
                    let has_children = sidebar_items.iter().any(|child| {
                        if let SidebarItem::File {
                            path: file_path, ..
                        } = child
                        {
                            file_path.starts_with(&format!("{}/", path))
                        } else {
                            false
                        }
                    });
                    let status_symbol = if has_children {
                        if collapsed_dirs.contains(path) {
                            "▶"
                        } else {
                            "▼"
                        }
                    } else {
                        " "
                    };
                    (
                        indent,
                        status_symbol.to_string(),
                        None,
                        format!(" {}", name),
                        false,
                    )
                }
                SidebarItem::File {
                    name,
                    file_index,
                    depth,
                    status,
                    ..
                } => {
                    let indent = "  ".repeat(*depth);
                    let status_color = match status {
                        FileStatus::Modified => Some(t.ui.status_modified),
                        FileStatus::Added => Some(t.ui.status_added),
                        FileStatus::Deleted => Some(t.ui.status_deleted),
                    };
                    let status_symbol = status.symbol().to_string();
                    (
                        indent,
                        status_symbol,
                        status_color,
                        format!(" {}", name),
                        *file_index == current_file,
                    )
                }
            };

            let is_selected = i == sidebar_selected;
            let base_style = if is_selected {
                Style::default().fg(t.ui.selection_fg).bg(if is_focused {
                    t.ui.selection_bg
                } else {
                    t.ui.border_unfocused
                })
            } else if is_current_file {
                Style::default().fg(t.ui.highlight)
            } else {
                Style::default()
            };

            let status_style = if is_selected {
                base_style
            } else if let Some(color) = status_color {
                Style::default().fg(color)
            } else {
                base_style
            };

            Line::from(vec![
                Span::styled(prefix, base_style),
                Span::styled(status_symbol, status_style),
                Span::styled(name, base_style),
            ])
        })
        .collect();

    let border_style = if is_focused {
        Style::default().fg(t.ui.border_focused)
    } else {
        Style::default().fg(t.ui.border_unfocused)
    };
    let muted_style = Style::default().fg(t.ui.text_muted);

    let title = Line::from(vec![
        Span::styled(" [1] Files ", border_style),
        Span::styled(format!("· {} ", total_files), muted_style),
        Span::styled(
            format!("+{}", total_added),
            Style::default().fg(t.ui.stats_added),
        ),
        Span::raw(" "),
        Span::styled(
            format!("-{}", total_removed),
            Style::default().fg(t.ui.stats_removed),
        ),
        Span::raw(" "),
    ]);

    let visible_lines: Vec<Line> = lines
        .into_iter()
        .skip(sidebar_scroll)
        .take(visible_height)
        .collect();

    // Drop the right border so the sidebar shares a single vertical line with
    // the adjacent diff panel. The parent renderer fixes up the corner cells
    // at the boundary so the joined borders use `┬` / `┴` junctions.
    let borders = Borders::TOP | Borders::LEFT | Borders::BOTTOM;

    let para = Paragraph::new(visible_lines)
        .style(Style::default().bg(bg))
        .scroll((0, sidebar_h_scroll))
        .block(
            Block::default()
                .title(title)
                .borders(borders)
                .border_style(border_style)
                .style(Style::default().bg(bg)),
        );

    frame.render_widget(para, area);
}
