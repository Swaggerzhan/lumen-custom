use ratatui::{prelude::*, widgets::Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::command::diff::chat::Attach;
use crate::command::diff::search::{SearchMode, SearchState};
use crate::command::diff::theme;
use crate::command::diff::PrInfo;

pub struct FooterData<'a> {
    pub filename: &'a str,
    pub commit_ref: &'a str,
    pub pr_info: Option<&'a PrInfo>,
    pub watching: bool,
    pub attach: Attach<'a>,
    pub line_stats_added: usize,
    pub line_stats_removed: usize,
    pub hunk_count: usize,
    pub focused_hunk: Option<usize>,
    pub search_state: &'a SearchState,
    pub area_width: u16,
}

/// Truncates a file path by abbreviating directory names to their first character.
/// For example: "aadfadf/bsdff/casdfdsf/config.rs" -> "a/b/casdfdsf/config.rs"
/// Keeps the last directory component and filename intact when possible.
pub fn truncate_path(path: &str, max_len: usize) -> String {
    if path.width() <= max_len {
        return path.to_string();
    }

    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() <= 1 {
        return truncate_text(path, max_len);
    }

    // Start by abbreviating directories from the beginning
    let filename = parts[parts.len() - 1];
    let dirs = &parts[..parts.len() - 1];

    // Try progressively abbreviating more directories from the start
    for abbrev_count in 0..=dirs.len() {
        let mut result_parts: Vec<String> = Vec::new();

        // Abbreviate first `abbrev_count` directories to first char
        for (i, dir) in dirs.iter().enumerate() {
            if i < abbrev_count {
                // Abbreviate to first character
                if let Some(first_char) = dir.chars().next() {
                    result_parts.push(first_char.to_string());
                }
            } else {
                result_parts.push((*dir).to_string());
            }
        }
        result_parts.push(filename.to_string());

        let result = result_parts.join("/");
        if result.width() <= max_len {
            return result;
        }
    }

    // If still too long after abbreviating all dirs, truncate the filename
    let abbreviated_dirs: Vec<String> = dirs
        .iter()
        .filter_map(|d| d.chars().next().map(|c| c.to_string()))
        .collect();
    let prefix = if abbreviated_dirs.is_empty() {
        String::new()
    } else {
        format!("{}/", abbreviated_dirs.join("/"))
    };

    if prefix.width() > max_len {
        return truncate_text(&format!("{prefix}{filename}"), max_len);
    }
    let remaining = max_len - prefix.width();
    format!("{}{}", prefix, truncate_text(filename, remaining))
}

fn truncate_text(text: &str, max_width: usize) -> String {
    if text.width() <= max_width {
        return text.to_string();
    }
    let suffix = &"..."[..max_width.min(3)];
    let available = max_width - suffix.len();
    let mut width = 0;
    let end = text
        .char_indices()
        .find_map(|(idx, ch)| {
            width += ch.width().unwrap_or(0);
            (width > available).then_some(idx)
        })
        .unwrap_or(text.len());
    format!("{}{suffix}", &text[..end])
}

pub fn attach_line(attach: Attach<'_>, max_width: usize) -> Line<'static> {
    let ui = &theme::get().ui;
    let muted = Style::default().fg(ui.text_muted).bg(ui.bg);
    let Some(session) = attach.session else {
        let label = if max_width >= "OpenCode Attach: None".width() {
            "OpenCode Attach: None"
        } else if max_width >= "OC None".width() {
            "OC None"
        } else if max_width >= "None".width() {
            "None"
        } else if max_width >= 2 {
            "OC"
        } else if max_width == 1 {
            "…"
        } else {
            ""
        };
        return Line::styled(label, muted);
    };

    let status = match attach.active {
        Some(true) => "● Active",
        Some(false) => "○ Idle",
        None => "…",
    };
    // Reserve the Active width even while idle or waiting for synchronization.
    let status = format!(
        "{status}{}",
        " ".repeat("● Active".width() - status.width())
    );
    let label = session.label();
    let id_prefix_width = session.short_id().width() + 3;
    let min_label_width = label.width().min(id_prefix_width + 3);
    let full_fixed_width = "OpenCode Attach: ".width() + 2 + status.width();
    let (prefix, label, gap) = if max_width >= full_fixed_width + min_label_width {
        (
            "OpenCode Attach: ",
            truncate_text(&label, max_width - full_fixed_width),
            "  ",
        )
    } else {
        ("OC ", format!("[{}]", session.short_id()), " ")
    };
    let status_style = if attach.active == Some(true) {
        muted.fg(ui.highlight)
    } else {
        muted
    };
    if prefix.width() + label.width() + gap.width() + status.width() > max_width {
        let prefix = if max_width >= 3 + status.width() {
            "OC "
        } else {
            ""
        };
        let status = if max_width >= status.width() {
            status
        } else {
            status.chars().take(usize::from(max_width > 0)).collect()
        };
        return Line::from(vec![
            Span::styled(prefix, muted),
            Span::styled(status, status_style),
        ]);
    }
    Line::from(vec![
        Span::styled(prefix, muted),
        Span::styled(label, muted.fg(ui.text_secondary)),
        Span::styled(gap, muted),
        Span::styled(status, status_style),
    ])
}

fn compact_attach_width(attach: Attach<'_>) -> usize {
    if let Some(session) = attach.session {
        "OC [] ● Active".width() + session.short_id().width()
    } else {
        "OC None".width()
    }
}

pub fn render_footer(frame: &mut Frame, footer_area: Rect, data: FooterData) {
    let t = theme::get();
    let bg = t.ui.bg;
    let width = usize::from(footer_area.width);

    if data.search_state.is_active() {
        let prefix = match data.search_state.mode {
            SearchMode::InputForward => "/",
            SearchMode::Inactive => "",
        };
        let search_spans = vec![
            Span::styled(prefix, Style::default().fg(t.ui.highlight).bg(bg)),
            Span::styled(
                &data.search_state.query,
                Style::default().fg(t.ui.text_primary).bg(bg),
            ),
            Span::styled("_", Style::default().fg(t.ui.text_muted).bg(bg)),
        ];
        let search_line = Line::from(search_spans);
        let label = attach_line(data.attach, width.saturating_sub(search_line.width() + 1));
        let [search, attach] =
            Layout::horizontal([Constraint::Min(0), Constraint::Length(label.width() as u16)])
                .areas(footer_area);
        let style = Style::default().bg(bg);
        frame.render_widget(Paragraph::new(search_line).style(style), search);
        frame.render_widget(Paragraph::new(label).style(style), attach);
    } else {
        let watch_indicator = if data.watching { " watching" } else { "" };
        let max_filename_len = if data.search_state.has_query() {
            (data.area_width as usize).saturating_sub(80).min(40)
        } else {
            (data.area_width as usize).saturating_sub(60).min(50)
        };
        let truncated_filename = truncate_path(data.filename, max_filename_len);

        // Build stats spans (shown after filename)
        let stats_spans: Vec<Span> = if data.search_state.has_query() {
            vec![]
        } else {
            vec![
                Span::styled(" ", Style::default().bg(bg)),
                Span::styled(
                    format!("+{}", data.line_stats_added),
                    Style::default().fg(t.ui.stats_added).bg(bg),
                ),
                Span::styled(" ", Style::default().bg(bg)),
                Span::styled(
                    format!("-{}", data.line_stats_removed),
                    Style::default().fg(t.ui.stats_removed).bg(bg),
                ),
            ]
        };

        let left_spans = if let Some(pr) = data.pr_info {
            // PR mode: show "base <- head #123" or "owner:base <- owner:head #123" for forks
            let is_fork = pr.head_repo_owner.as_ref() != Some(&pr.base_repo_owner);

            let base_label = if is_fork {
                format!(" {}:{} ", pr.base_repo_owner, pr.base_ref)
            } else {
                format!(" {} ", pr.base_ref)
            };

            let head_label = if is_fork {
                match &pr.head_repo_owner {
                    Some(owner) => format!(" {}:{} ", owner, pr.head_ref),
                    None => format!(" {} ", pr.head_ref), // Fork was deleted
                }
            } else {
                format!(" {} ", pr.head_ref)
            };

            let mut spans = vec![
                Span::styled(" ", Style::default().bg(bg)),
                Span::styled(
                    base_label,
                    Style::default()
                        .fg(t.ui.footer_branch_fg)
                        .bg(t.ui.footer_branch_bg),
                ),
                Span::styled(" <- ", Style::default().fg(t.ui.text_muted).bg(bg)),
                Span::styled(
                    head_label,
                    Style::default()
                        .fg(t.ui.footer_branch_fg)
                        .bg(t.ui.footer_branch_bg),
                ),
                Span::styled(" ", Style::default().bg(bg)),
                Span::styled(
                    truncated_filename,
                    Style::default().fg(t.ui.text_secondary).bg(bg),
                ),
            ];
            spans.extend(stats_spans);
            spans
        } else {
            // Normal diff mode: show commit reference
            let mut spans = vec![
                Span::styled(" ", Style::default().bg(bg)),
                Span::styled(
                    format!(" {} ", data.commit_ref),
                    Style::default()
                        .fg(t.ui.footer_branch_fg)
                        .bg(t.ui.footer_branch_bg),
                ),
                Span::styled(" ", Style::default().bg(bg)),
                Span::styled(
                    truncated_filename,
                    Style::default().fg(t.ui.text_secondary).bg(bg),
                ),
            ];
            spans.extend(stats_spans);
            spans.push(Span::styled(watch_indicator, Style::default().fg(t.ui.watching).bg(bg)));
            spans
        };

        let right_spans: Vec<Span> = if data.search_state.has_query() {
            let match_count = data.search_state.match_count();
            let current_idx = data
                .search_state
                .current_match_index()
                .map(|i| i + 1)
                .unwrap_or(0);
            let search_info = if match_count > 0 {
                format!(
                    "[{}/{}] /{} ",
                    current_idx, match_count, data.search_state.query
                )
            } else {
                format!("[0/0] /{} ", data.search_state.query)
            };
            vec![
                Span::styled(
                    search_info,
                    Style::default().fg(t.ui.highlight).bg(bg),
                ),
                Span::styled(
                    " n/N or ↓/↑ matches ",
                    Style::default().fg(t.ui.text_muted).bg(bg),
                ),
            ]
        } else {
            vec![
                Span::styled(
                    if let Some(idx) = data.focused_hunk {
                        format!(
                            "({}/{} {}) ",
                            idx + 1,
                            data.hunk_count,
                            if data.hunk_count == 1 {
                                "hunk"
                            } else {
                                "hunks"
                            }
                        )
                    } else {
                        format!(
                            "({} {}) ",
                            data.hunk_count,
                            if data.hunk_count == 1 {
                                "hunk"
                            } else {
                                "hunks"
                            }
                        )
                    },
                    Style::default().fg(t.ui.text_muted).bg(bg),
                ),
                Span::styled(
                    " ? help ",
                    Style::default().fg(t.ui.text_muted).bg(bg),
                ),
            ]
        };

        let left_line = Line::from(left_spans);
        let right_line = Line::from(right_spans);
        let compact_width = compact_attach_width(data.attach).min(width);
        let attach_width = (width / 2)
            .max(compact_width)
            .min(width.saturating_sub(right_line.width()).max(compact_width));
        let label = attach_line(data.attach, attach_width);
        let right_width = right_line.width().min(width - label.width());
        let left_width = left_line.width().min(width - label.width() - right_width);
        let [left, gap, right, attach] = Layout::horizontal([
            Constraint::Length(left_width as u16),
            Constraint::Min(0),
            Constraint::Length(right_width as u16),
            Constraint::Length(label.width() as u16),
        ])
        .areas(footer_area);
        let style = Style::default().bg(bg);
        frame.render_widget(Paragraph::new(left_line).style(style), left);
        frame.buffer_mut().set_style(gap, style);
        frame.render_widget(Paragraph::new(right_line).style(style), right);
        frame.render_widget(Paragraph::new(label).style(style), attach);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::diff::opencode::Session;
    use ratatui::backend::TestBackend;

    fn session() -> Session {
        Session {
            id: "session_123456789".into(),
            title: Some("缓存更新与中文标题".into()),
        }
    }

    fn footer(width: u16, search_state: &SearchState) -> String {
        let session = session();
        let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
        let data = FooterData {
            filename: "目录/很长的中文文件名称以及更多内容.rs",
            commit_ref: "feature/refresh-reviews",
            pr_info: None,
            watching: true,
            attach: Attach {
                session: Some(&session),
                active: Some(false),
            },
            line_stats_added: 18,
            line_stats_removed: 4,
            hunk_count: 1,
            focused_hunk: Some(0),
            search_state,
            area_width: width,
        };
        let frame = terminal
            .draw(|frame| render_footer(frame, frame.area(), data))
            .unwrap();
        if width == 220 {
            assert_eq!(frame.buffer[(110, 0)].bg, theme::get().ui.bg);
        }
        frame.buffer.content.iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn chinese_widths_and_attach_status_columns_are_stable() {
        let session = session();
        let session = Some(&session);
        for width in 0..=64 {
            assert!(truncate_path("目录/中文文件名.rs", width).width() <= width);
            let reference = attach_line(
                Attach {
                    session,
                    active: None,
                },
                width,
            );
            for active in [None, Some(false), Some(true)] {
                let line = attach_line(Attach { session, active }, width);
                assert!(line.width() <= width);
                assert_eq!(line.width(), reference.width());
                if width >= 22 {
                    assert_eq!(&line.spans[..3], &reference.spans[..3]);
                    assert_eq!(line.spans[3].width(), 8);
                }
            }
        }
    }

    #[test]
    fn long_branches_leave_attach_and_review_navigation_visible() {
        for width in [220, 120, 100, 90, 80, 75, 64, 33, 22] {
            let text = footer(width, &SearchState::default());
            assert!(text.contains("[23456789]") && text.ends_with("○ Idle  "));
            if width >= 64 {
                assert!(text.contains("(1/1 hunk)") && text.contains("? help"));
            }
            if width == 120 {
                assert!(text.contains("OpenCode Attach:"));
                assert!(text.replace(' ', "").contains("[23456789]缓存更新"));
            }
        }
        for query in ["中文".into(), "中文".repeat(80)] {
            let search = SearchState {
                mode: SearchMode::InputForward,
                query,
                ..Default::default()
            };
            let text = footer(80, &search).replace(' ', "");
            assert!(text.starts_with("/中文"));
            assert_eq!(text.contains("[23456789]"), search.query.width() < 80);
        }
    }
}
