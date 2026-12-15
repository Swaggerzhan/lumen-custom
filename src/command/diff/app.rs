use std::collections::VecDeque;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use crossterm::{
    cursor::SetCursorStyle,
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        KeyboardEnhancementFlags, MouseEventKind, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::prelude::*;

/// Writer that drives the TUI. Falls back to /dev/tty when stdout is
/// captured (e.g. when an agent shim does `output=$(lumen diff)`),
/// so the alternate-screen escapes don't pollute the captured stdout
/// and we can reserve stdout for exported annotations.
fn open_tui_writer() -> io::Result<Box<dyn Write + Send>> {
    if io::stdout().is_terminal() {
        return Ok(Box::new(io::stdout()));
    }
    #[cfg(unix)]
    {
        if let Ok(f) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
        {
            return Ok(Box::new(f));
        }
    }
    Ok(Box::new(io::stdout()))
}

fn enter_tui(writer: &mut impl Write, mouse: bool) -> io::Result<()> {
    enable_raw_mode()?;
    execute!(writer, EnterAlternateScreen)?;
    if mouse {
        execute!(writer, EnableMouseCapture)?;
    }
    // Disambiguate Shift+Enter on terminals that support the kitty keyboard protocol.
    let _ = execute!(
        writer,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    Ok(())
}

fn leave_tui(writer: &mut impl Write, mouse: bool) -> io::Result<()> {
    let _ = execute!(writer, PopKeyboardEnhancementFlags);
    if mouse {
        execute!(writer, DisableMouseCapture)?;
    }
    execute!(writer, LeaveAlternateScreen)?;
    disable_raw_mode()
}

use super::annotation::{AnnotationEditor, AnnotationEditorResult};
use super::chat::Chat;
use super::coordinates::{extract_selected_text, PanelLayout};
use super::git::{
    get_current_branch, load_file_diffs, load_pr_file_diffs, load_single_commit_diffs,
};
use super::global_search::GlobalSearchMode;
use super::highlight;
use super::opencode;
use super::render::modal::{OpenCodeTask, OpenCodeUpdate, SessionAction};
use super::render::{
    render_diff, render_empty_state, truncate_path, FilePickerItem, GlobalSearchState, KeyBind,
    KeyBindSection, Modal, ModalContent, ModalFileStatus, ModalResult,
};
use super::state::{Annotation, AppState, DiffViewport, PendingKey};
use super::theme;
use super::types::{
    CursorPosition, DiffComparison, DiffFullscreen, DiffPanelFocus, FileDiff, FileStatus,
    FocusedPanel, SelectionMode, SidebarItem,
};
use super::watcher::setup_watcher;
use super::{DiffOptions, PrInfo};

use crate::commit_reference::CommitReference;
use crate::vcs::{StackedCommitInfo, VcsBackend};

/// Navigate to a different commit in stacked mode.
/// Returns true if navigation was successful.
fn navigate_stacked_commit(
    state: &mut AppState,
    new_index: usize,
    options: &DiffOptions,
    backend: &dyn VcsBackend,
) -> bool {
    if new_index >= state.stacked_commits.len() {
        return false;
    }
    state.current_commit_index = new_index;
    if let Some(commit) = state.stacked_commits.get(new_index) {
        let review = load_single_commit_diffs(&commit.commit_id, &options.file, backend);
        state.reload(review);
        true
    } else {
        false
    }
}

/// Adjust sidebar scroll to ensure the selected item is visible.
fn ensure_sidebar_visible(state: &mut AppState, visible_height: usize) {
    if state.sidebar_selected >= state.sidebar_scroll + visible_height {
        state.sidebar_scroll = state.sidebar_selected.saturating_sub(visible_height) + 1;
    } else if state.sidebar_selected < state.sidebar_scroll {
        state.sidebar_scroll = state.sidebar_selected;
    }
}

#[derive(Debug, PartialEq)]
enum Chord {
    Unhandled,
    Consumed,
    FindLines,
}

/// Consume navigation chords in normal mode only; input fields handle their own keys.
fn handle_navigation_chord(
    state: &mut AppState,
    key: event::KeyEvent,
    visible_height: usize,
) -> Chord {
    let pending = std::mem::take(&mut state.pending_key);
    match (pending, key.code, key.modifiers) {
        (PendingKey::Window, KeyCode::Char('h'), KeyModifiers::NONE) => {
            state.show_sidebar = true;
            state.focused_panel = FocusedPanel::Sidebar;
            let height = visible_height.saturating_sub(1 + usize::from(state.stacked_mode));
            ensure_sidebar_visible(state, height.max(1));
        }
        (PendingKey::Window, KeyCode::Char('l'), KeyModifiers::NONE) => {
            state.focused_panel = FocusedPanel::DiffView;
        }
        (PendingKey::Space, KeyCode::Char('f'), KeyModifiers::NONE) => {
            state.pending_key = PendingKey::SpaceF;
        }
        (PendingKey::SpaceF, KeyCode::Char('l'), KeyModifiers::NONE) => return Chord::FindLines,
        // Cancel an incomplete chord without executing its last key.
        (PendingKey::Window | PendingKey::Space | PendingKey::SpaceF, _, _) => {}
        (_, KeyCode::Char(' '), KeyModifiers::NONE) => state.pending_key = PendingKey::Space,
        (_, KeyCode::Char('w'), KeyModifiers::CONTROL) => state.pending_key = PendingKey::Window,
        (PendingKey::G, KeyCode::Char('g'), _) => state.move_cursor_to(0),
        (_, KeyCode::Char('g'), _) => state.pending_key = PendingKey::G,
        _ => return Chord::Unhandled,
    }
    Chord::Consumed
}

/// Compute the largest horizontal scroll offset that still keeps content
/// in view for the current file. Walks `side_by_side` for the longest line
/// on each side and compares against the panel widths from `PanelLayout`.
fn max_h_scroll(state: &mut AppState, term_width: u16) -> u16 {
    if state.settings.wrap {
        return 0;
    }
    if state.file_diffs.is_empty() {
        return 0;
    }
    let diff = &state.file_diffs[state.current_file];
    if diff.is_binary {
        return 0;
    }

    let sidebar_width = if state.show_sidebar {
        (term_width / 4).clamp(20, 35)
    } else {
        0
    };
    // The renderer collapses to a single panel for added or deleted files,
    // regardless of the diff_fullscreen toggle, so mirror that here.
    let effective_fullscreen = if diff.old_content.is_empty() && !diff.new_content.is_empty() {
        DiffFullscreen::NewOnly
    } else if !diff.old_content.is_empty() && diff.new_content.is_empty() {
        DiffFullscreen::OldOnly
    } else {
        state.diff_fullscreen
    };
    let layout = PanelLayout::calculate(
        term_width,
        sidebar_width,
        state.show_sidebar,
        effective_fullscreen,
    );

    state.ensure_cache();
    let sbs = state.side_by_side_ref();
    let mut max_old = 0usize;
    let mut max_new = 0usize;
    for line in sbs {
        if let Some((_, text)) = &line.old_line {
            max_old = max_old.max(text.chars().count());
        }
        if let Some((_, text)) = &line.new_line {
            max_new = max_new.max(text.chars().count());
        }
    }

    // Per-row overhead before the text: focus indicator (1 col) + line-number
    // gutter (5 cols). The new panel drops its indicator when it's rendered
    // alongside the old panel.
    let gutter = layout.gutter_width as usize;
    let old_overhead = layout.focus_indicator_width as usize + gutter;
    let new_overhead = if layout.old_panel_width > 0 {
        gutter
    } else {
        layout.focus_indicator_width as usize + gutter
    };

    let old_overflow = if layout.old_panel_width > 0 {
        (max_old + old_overhead).saturating_sub(layout.old_panel_width as usize)
    } else {
        0
    };
    let new_overflow = if layout.new_panel_width > 0 {
        (max_new + new_overhead).saturating_sub(layout.new_panel_width as usize)
    } else {
        0
    };

    old_overflow.max(new_overflow).min(u16::MAX as usize) as u16
}

/// Clamp `state.h_scroll` against the rightmost meaningful offset for the
/// current file and terminal width.
fn clamp_h_scroll(state: &mut AppState, term_width: u16) {
    let max = max_h_scroll(state, term_width);
    if state.h_scroll > max {
        state.h_scroll = max;
    }
}

/// Largest sidebar horizontal scroll offset that keeps a file/directory entry
/// in view. Computed from the longest visible label minus the sidebar's inner
/// content width.
fn max_sidebar_h_scroll(state: &AppState, term_width: u16) -> u16 {
    if !state.show_sidebar {
        return 0;
    }
    let sidebar_width = (term_width / 4).clamp(20, 35) as usize;
    // The left border and viewport track each occupy one column.
    let inner_width = sidebar_width.saturating_sub(2);

    let mut max_label = 0usize;
    for item in &state.sidebar_items {
        let len = match item {
            SidebarItem::Directory { name, depth, .. } | SidebarItem::File { name, depth, .. } => {
                depth * 2 + 2 + name.chars().count()
            }
        };
        max_label = max_label.max(len);
    }
    max_label.saturating_sub(inner_width).min(u16::MAX as usize) as u16
}

/// Clamp `state.sidebar_h_scroll` against the rightmost meaningful offset.
fn clamp_sidebar_h_scroll(state: &mut AppState, term_width: u16) {
    let max = max_sidebar_h_scroll(state, term_width);
    if state.sidebar_h_scroll > max {
        state.sidebar_h_scroll = max;
    }
}

/// Find the side_by_side array index for a given file line number on a specific panel.
fn find_sbs_index_for_line(
    side_by_side: &[super::types::DiffLine],
    panel: DiffPanelFocus,
    line_num: usize,
) -> Option<usize> {
    side_by_side
        .iter()
        .position(|dl| dl.line_number(panel) == Some(line_num))
}

/// Format an annotation for display in the annotations list.
fn format_annotation_preview(annotation: &Annotation) -> String {
    let preview = annotation.content.lines().next().unwrap_or("");
    let preview = if let Some((end, _)) = preview.char_indices().nth(40) {
        format!("{}...", &preview[..end])
    } else {
        preview.to_string()
    };
    let truncated_filename = truncate_path(&annotation.filename, 30);
    let line_display = annotation.line_range_display();
    let label = annotation.target_label();
    format!(
        "{}:{} [{}] | {} | {}",
        truncated_filename,
        line_display,
        label,
        preview,
        annotation.format_time()
    )
}

fn focus_annotation(
    state: &mut AppState,
    id: u64,
    options: &DiffOptions,
    backend: &dyn VcsBackend,
) -> Option<Annotation> {
    let ann = state.get_annotation_by_id(id)?.clone();
    if ann.comparison != state.comparison {
        let index = state
            .stacked_commits
            .iter()
            .position(|commit| commit.commit_id.starts_with(ann.comparison.target.as_str()))?;
        if !navigate_stacked_commit(state, index, options, backend)
            || ann.comparison != state.comparison
        {
            return None;
        }
    }
    let file = state
        .file_diffs
        .iter()
        .position(|f| f.filename == ann.filename)?;
    state.select_file(file);
    if let Some(line) = find_sbs_index_for_line(
        state.side_by_side_ref(),
        ann.target.panel,
        ann.target.start_line,
    ) {
        state.viewport = DiffViewport::new(line);
        state.focused_hunk = state
            .hunks_ref()
            .partition_point(|&h| h <= line)
            .checked_sub(1);
    }
    Some(ann)
}

pub fn run_app_with_pr(
    options: DiffOptions,
    pr_info: PrInfo,
    backend: &dyn VcsBackend,
) -> io::Result<()> {
    match load_pr_file_diffs(&pr_info) {
        Ok(file_diffs) => {
            let review = (file_diffs, pr_info.comparison());
            run_app_internal(options, Some(pr_info), review, None, backend)
        }
        Err(_) => std::process::exit(1),
    }
}

pub fn run_app(
    options: DiffOptions,
    pr_info: Option<PrInfo>,
    backend: &dyn VcsBackend,
) -> io::Result<()> {
    let review = load_file_diffs(&options, backend);
    run_app_internal(options, pr_info, review, None, backend)
}

pub fn run_app_stacked(
    options: DiffOptions,
    commits: Vec<StackedCommitInfo>,
    backend: &dyn VcsBackend,
) -> io::Result<()> {
    // Load the first commit's diff
    let first_commit = &commits[0];
    let review = load_single_commit_diffs(&first_commit.commit_id, &options.file, backend);
    run_app_internal(options, None, review, Some(commits), backend)
}

fn pick_session(action: SessionAction) -> Modal {
    Modal::opencode_request(OpenCodeTask::LoadSessions, move || {
        Ok(OpenCodeUpdate::Sessions {
            sessions: opencode::list_sessions()?,
            action,
        })
    })
}

fn send_review(session: Option<&opencode::Session>, text: String) -> Modal {
    let Some(session) = session else {
        return pick_session(SessionAction::Send(text));
    };
    let id = session.id.clone();
    Modal::opencode_request(OpenCodeTask::Send, move || {
        opencode::send_annotations(&id, &text)?;
        Ok(OpenCodeUpdate::Queued)
    })
}

fn render_overlay(
    frame: &mut Frame,
    modal: Option<&Modal>,
    chat: &mut Chat,
    queued_at: Option<Instant>,
) {
    if let Some(modal) = modal {
        modal.render(frame);
    } else if chat.is_open() {
        chat.render(frame);
    } else if queued_at.is_some_and(|at| at.elapsed() < Duration::from_secs(3)) {
        let area = frame.area();
        let t = theme::get();
        let footer = Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1);
        let message = " Review queued in OpenCode ";
        let label = super::render::attach_line(
            chat.attach(),
            usize::from(area.width).saturating_sub(message.len()),
        );
        frame.render_widget(ratatui::widgets::Clear, footer);
        frame.render_widget(
            ratatui::widgets::Paragraph::new(message)
                .style(Style::default().fg(t.ui.text_primary).bg(t.ui.bg)),
            footer,
        );
        frame.render_widget(label.right_aligned(), footer);
    }
}

fn run_app_internal(
    options: DiffOptions,
    mut pr_info: Option<PrInfo>,
    review: (Vec<FileDiff>, DiffComparison),
    stacked_commits: Option<Vec<StackedCommitInfo>>,
    backend: &dyn VcsBackend,
) -> io::Result<()> {
    theme::init(options.theme.as_deref());
    highlight::init();

    let mut state = AppState::new(review, options.focus.as_deref());
    state.settings.wrap = options.wrap;
    state.set_vcs_name(backend.name());
    let cwd = std::env::current_dir()?;
    let cwd_prefix = backend
        .workdir()
        .and_then(|root| cwd.strip_prefix(root).ok())
        .unwrap_or(Path::new(""));

    // The footer displays the requested ref; annotations use the resolved comparison.
    let diff_ref_str = if let Some(pr) = &pr_info {
        Some(format!(
            "PR #{} ({}...{})",
            pr.number, pr.base_ref, pr.head_ref
        ))
    } else {
        options.reference.as_ref().map(|r| match r {
            CommitReference::Single(s) => s.clone(),
            CommitReference::Range { from, to } => format!("{}..{}", from, to),
            CommitReference::TripleDots { from, to } => format!("{}...{}", from, to),
            CommitReference::RangeToWorkingTree { from } => format!("{}..-", from),
        })
    };

    // Initialize stacked mode if commits were provided
    if let Some(commits) = stacked_commits {
        state.init_stacked_mode(commits);
    }

    // Now enter TUI mode. Use /dev/tty when stdout is captured so the
    // alternate-screen escapes go to the real terminal, not the pipe.
    let mut tui_writer = open_tui_writer()?;
    enter_tui(&mut tui_writer, options.mouse)?;

    let mut terminal = Terminal::new(CrosstermBackend::new(tui_writer))?;

    state.watching = options.watch && pr_info.is_none();
    let (mut _watch_handle, mut watch_rx) = if state.watching && pr_info.is_none() {
        if let Some((handle, rx)) = setup_watcher() {
            (Some(handle), Some(rx))
        } else {
            state.watching = false;
            (None, None)
        }
    } else {
        (None, None)
    };

    let mut active_modal: Option<Modal> = None;
    let mut cursor_style = SetCursorStyle::DefaultUserShape;
    let mut annotation_editor: Option<AnnotationEditor> = None;
    let mut pending_events: VecDeque<Event> = VecDeque::new();
    let mut print_annotations_on_exit = false;
    let mut chat = Chat::default();
    let mut queued_at = None;

    'main: loop {
        chat.tick();
        if let Some(result) = active_modal.as_ref().and_then(Modal::opencode_result) {
            active_modal = match result {
                Ok(OpenCodeUpdate::Sessions { sessions, action }) => Some(if sessions.is_empty() {
                    Modal::info(
                        "OpenCode",
                        "当前项目没有会话，请先在 OpenCode 中创建会话。",
                    )
                } else {
                    Modal::opencode_sessions(sessions, chat.attach().session, action)
                }),
                Ok(OpenCodeUpdate::Queued) => {
                    // Keep an immediate draft open through selection and any errors.
                    annotation_editor = None;
                    queued_at = Some(Instant::now());
                    None
                }
                Err(message) => Some(Modal::info("OpenCode", message)),
            };
        }
        if watch_rx.as_ref().is_some_and(|rx| rx.try_recv().is_ok()) {
            state.needs_reload = true;
        }

        let search_mode = match active_modal.as_ref().map(|modal| &modal.content) {
            Some(ModalContent::GlobalSearch { state, .. }) => Some(state.mode),
            _ => None,
        };
        let style = if search_mode == Some(GlobalSearchMode::LineInsert) || chat.inserting() {
            SetCursorStyle::SteadyBar
        } else if chat.is_open() {
            SetCursorStyle::SteadyBlock
        } else {
            SetCursorStyle::DefaultUserShape
        };
        if std::mem::discriminant(&style) != std::mem::discriminant(&cursor_style) {
            execute!(terminal.backend_mut(), style)?;
            cursor_style = style;
        }

        // Drafts and search results refer to the comparison that was open at creation.
        if state.needs_reload
            && annotation_editor.is_none()
            && search_mode.is_none()
            && !chat.is_open()
        {
            let review = if let Some(ref pr) = pr_info {
                match pr.refresh().and_then(|updated| {
                    let files = load_pr_file_diffs(&updated)?;
                    Ok((files, updated))
                }) {
                    Ok((files, updated)) => {
                        let comparison = updated.comparison();
                        pr_info = Some(updated);
                        (files, comparison)
                    }
                    Err(e) => {
                        eprintln!("Warning: failed to reload PR diffs: {}", e);
                        state.needs_reload = false;
                        continue;
                    }
                }
            } else if let Some(commit) = state.current_commit() {
                load_single_commit_diffs(&commit.commit_id, &options.file, backend)
            } else {
                load_file_diffs(&options, backend)
            };

            state.reload(review);
        }

        if state.file_diffs.is_empty() {
            terminal.draw(|frame| {
                render_empty_state(frame, state.watching, chat.attach());
                render_overlay(frame, active_modal.as_ref(), &mut chat, queued_at);
            })?;
        } else {
            // Use cached side_by_side (avoids recomputing diff every frame during drag etc.)
            state.update_search_matches();
            // Ensure highlighters are cached (only recomputed when file changes)
            state.get_highlighters();
            let mut overview = std::mem::take(&mut state.overview);
            let diff = &state.file_diffs[state.current_file];
            let side_by_side = state.side_by_side_ref();
            let hunks = state.hunks_ref();
            let (old_hl, new_hl) = state.highlighters_ref().unwrap();
            let hunk_count = hunks.len();
            let branch_fallback = get_current_branch(backend);
            let commit_ref = diff_ref_str.as_deref().unwrap_or(&branch_fallback);
            let row_offset = std::cell::Cell::new(0usize);
            let gaps_cell = std::cell::RefCell::new(Vec::new());
            let rects_cell = std::cell::RefCell::new(Vec::new());
            let editor_rect_cell: std::cell::Cell<Option<ratatui::layout::Rect>> = std::cell::Cell::new(None);
            let mut viewport = state.viewport;
            terminal.draw(|frame| {
                let (offset, gaps, rects, er) = render_diff(
                    frame,
                    diff,
                    &state.file_diffs,
                    &state.cached_trees,
                    &state.sidebar_items,
                    &state.sidebar_visible,
                    &state.collapsed_dirs,
                    state.current_file,
                    &mut viewport,
                    &mut overview,
                    if state.settings.wrap {
                        0
                    } else {
                        state.h_scroll
                    },
                    state.watching,
                    state.show_sidebar,
                    state.focused_panel,
                    state.sidebar_selected,
                    state.sidebar_scroll,
                    state.sidebar_h_scroll,
                    &state.settings,
                    hunk_count,
                    state.diff_fullscreen,
                    &state.search_state,
                    commit_ref,
                    pr_info.as_ref(),
                    state.focused_hunk,
                    &hunks,
                    state.stacked_mode,
                    state.current_commit(),
                    state.current_commit_index,
                    state.stacked_commits.len(),
                    &side_by_side,
                    state.vcs_name,
                    state.annotations_for_file(&diff.filename),
                    &state.selection,
                    old_hl,
                    new_hl,
                    state.total_added,
                    state.total_removed,
                    annotation_editor.as_ref(),
                    active_modal.is_none() && !state.search_state.is_active() && !chat.is_open(),
                    chat.attach(),
                );
                row_offset.set(offset);
                *rects_cell.borrow_mut() = rects;
                editor_rect_cell.set(er);

                // Selection action tooltip (shown after drag completes)
                if state.show_selection_tooltip
                    && state.selection.is_active()
                    && !state.is_dragging
                    && annotation_editor.is_none()
                    && active_modal.is_none()
                    && !chat.is_open()
                {
                    let t = theme::get();
                    let term = frame.area();
                    let header_h: u16 = if state.stacked_mode { 1 } else { 0 };
                    let sidebar_w: u16 = if state.show_sidebar {
                        (term.width / 4).clamp(20, 35)
                    } else {
                        0
                    };
                    let layout = PanelLayout::calculate(
                        term.width,
                        sidebar_w,
                        state.show_sidebar,
                        state.diff_fullscreen,
                    );

                    let sel = &state.selection;
                    let (_, sel_end) = sel.normalized_range();
                    let scroll_usize = viewport.top;

                    if sel_end.line >= scroll_usize {
                        let content_y = sel_end.line - scroll_usize;

                        // Account for annotation overlay gaps
                        let mut cum_gaps: u16 = 0;
                        for &(after_line, gap_h) in &gaps {
                            if after_line < content_y {
                                cum_gaps += gap_h as u16;
                            }
                        }

                        // Position below the selection end
                        let screen_y =
                            header_h + 1 + offset as u16 + content_y as u16 + cum_gaps + 1;

                        let (panel_x, panel_w) = match sel.panel {
                            DiffPanelFocus::Old => (layout.old_panel_x, layout.old_panel_width),
                            DiffPanelFocus::New => (layout.new_panel_x, layout.new_panel_width),
                            _ => (0, 0),
                        };

                        if panel_w > 0 && screen_y < term.height.saturating_sub(1) {
                            let tip_w: u16 = 15;
                            let tip_h: u16 = 1;

                            let cx = layout.content_x_offset(sel.panel);
                            let tip_x =
                                (panel_x + cx).min(panel_x + panel_w.saturating_sub(tip_w + 1));

                            let tip_area = Rect::new(tip_x, screen_y, tip_w.min(panel_w), tip_h);

                            let bg = t.ui.footer_branch_bg;
                            let key_style = Style::default().fg(t.ui.text_primary).bg(bg).bold();
                            let desc_style = Style::default().fg(t.ui.text_muted).bg(bg);
                            let tip_line = Line::from(vec![
                                Span::styled(" y", key_style),
                                Span::styled(" copy ", desc_style),
                                Span::styled("esc", key_style),
                                Span::styled("   ", desc_style),
                            ]);

                            frame.render_widget(ratatui::widgets::Clear, tip_area);
                            frame.render_widget(
                                ratatui::widgets::Paragraph::new(tip_line)
                                    .style(Style::default().bg(bg)),
                                tip_area,
                            );
                        }
                    }
                }

                *gaps_cell.borrow_mut() = gaps;
                // Editor is rendered inline by render_diff above; only the modal
                // (annotations list, file picker, etc.) sits on top of everything.
                render_overlay(frame, active_modal.as_ref(), &mut chat, queued_at);
            })?;
            state.viewport = viewport;
            state.overview = overview;
            state.content_row_offset = row_offset.get();
            state.annotation_overlay_gaps = gaps_cell.into_inner();
            state.annotation_rects = rects_cell.into_inner();
            state.editor_rect = editor_rect_cell.get();
        }

        // Poll for new events if no pending events
        if pending_events.is_empty() && event::poll(Duration::from_millis(100))? {
            pending_events.push_back(event::read()?);
        }

        // Process all pending events
        while let Some(current_event) = pending_events.pop_front() {
            let visible_height = terminal.size()?.height.saturating_sub(2) as usize;

            match current_event {
                Event::Key(key) if chat.is_open() && key.kind == KeyEventKind::Press => {
                    chat.handle_key(key);
                }
                Event::Mouse(_) if chat.is_open() => {}
                Event::Key(key)
                    if key.kind == KeyEventKind::Press && state.search_state.is_active() =>
                {
                    match key.code {
                        KeyCode::Esc => {
                            state.search_state.cancel();
                            state.mark_search_dirty();
                        }
                        KeyCode::Enter => {
                            state.search_state.confirm();
                            if state.search_state.has_query() {
                                if let Some(line) =
                                    state.search_state.jump_to_first_match(state.viewport.top)
                                {
                                    state.move_cursor_to(line);
                                }
                            }
                        }
                        // Word-erase: opt+backspace (macOS) / ctrl+w (readline).
                        // Listed BEFORE plain Backspace so the modified variant
                        // matches first.
                        KeyCode::Backspace if key.modifiers.contains(KeyModifiers::ALT) => {
                            state.search_state.erase_word();
                            state.mark_search_dirty();
                        }
                        KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            state.search_state.erase_word();
                            state.mark_search_dirty();
                        }
                        KeyCode::Backspace => {
                            state.search_state.pop_char();
                            state.mark_search_dirty();
                        }
                        // Exclude modified char keys so combos like opt+letter
                        // don't insert the letter into the query.
                        KeyCode::Char(c)
                            if !key.modifiers.contains(KeyModifiers::ALT)
                                && !key.modifiers.contains(KeyModifiers::CONTROL) =>
                        {
                            state.search_state.push_char(c);
                            state.mark_search_dirty();
                        }
                        _ => {}
                    }
                }
                Event::Key(key)
                    if key.kind == KeyEventKind::Press
                        && annotation_editor.is_some()
                        && active_modal.is_none() =>
                {
                    if let Some(editor) = annotation_editor.as_mut() {
                        match editor.handle_input(key) {
                            AnnotationEditorResult::Continue => {}
                            AnnotationEditorResult::Send => {
                                let text = state.format_draft(
                                    &editor.filename,
                                    editor.target,
                                    &editor.content(),
                                );
                                active_modal = Some(send_review(chat.attach().session, text));
                            }
                            AnnotationEditorResult::Save => {
                                let content = editor.content();
                                if let Some(id) = editor.id {
                                    // Editing existing annotation
                                    state.update_annotation(id, content);
                                } else {
                                    // New annotation
                                    state.add_annotation(
                                        editor.filename.clone(),
                                        editor.target,
                                        content,
                                        editor.created_at(),
                                    );
                                }
                                annotation_editor = None;
                            }
                            AnnotationEditorResult::Delete => {
                                if let Some(id) = editor.id {
                                    state.remove_annotation(id);
                                }
                                annotation_editor = None;
                            }
                            AnnotationEditorResult::Cancel => {
                                annotation_editor = None;
                            }
                        }
                    }
                }
                Event::Key(key) if key.kind == KeyEventKind::Press && active_modal.is_some() => {
                    if let Some(ref mut modal) = active_modal {
                        let term_height = terminal.size()?.height;
                        if let Some(result) = modal.handle_input(key, term_height) {
                            match result {
                                ModalResult::FileSelected(file_index) => {
                                    state.reveal_file(file_index);
                                    state.select_file(file_index);
                                    if let Some(idx) =
                                        state.sidebar_visible_index_for_file(state.current_file)
                                    {
                                        state.sidebar_selected = idx;
                                        let visible_height =
                                            terminal.size()?.height.saturating_sub(5) as usize;
                                        ensure_sidebar_visible(&mut state, visible_height);
                                    }
                                    active_modal = None;
                                }
                                ModalResult::AnnotationJump { annotation_id }
                                | ModalResult::AnnotationEdit { annotation_id } => {
                                    let Some(ann) = focus_annotation(
                                        &mut state,
                                        annotation_id,
                                        &options,
                                        backend,
                                    ) else {
                                        active_modal = Some(Modal::info(
                                            "Annotation",
                                            "This file or revision is no longer in the diff. The annotation can still be exported.",
                                        ));
                                        continue;
                                    };
                                    if matches!(result, ModalResult::AnnotationEdit { .. }) {
                                        let editor = AnnotationEditor::new(ann.filename, ann.target)
                                            .with_existing(ann.id, &ann.content, ann.created_at);
                                        annotation_editor = Some(editor);
                                    }
                                    active_modal = None;
                                }
                                ModalResult::AnnotationDelete { annotation_id } => {
                                    state.remove_annotation(annotation_id);
                                    // Refresh the modal if there are still annotations
                                    if !state.annotations.is_empty() {
                                        let mut sorted_annotations = state.annotations.clone();
                                        sorted_annotations.sort_by_key(|a| a.created_at);
                                        let items: Vec<String> = sorted_annotations
                                            .iter()
                                            .map(format_annotation_preview)
                                            .collect();
                                        active_modal = Some(Modal::annotations(
                                            "Annotations",
                                            items,
                                            sorted_annotations,
                                        ));
                                    } else {
                                        active_modal = None;
                                    }
                                }
                                ModalResult::AnnotationCopyAll => {
                                    // Copy all annotations to clipboard
                                    let formatted = state.format_annotations_for_export();
                                    if let Ok(mut clipboard) = arboard::Clipboard::new() {
                                        let _ = clipboard.set_text(&formatted);
                                    }
                                    active_modal = None;
                                }
                                ModalResult::AnnotationExport(filename) => {
                                    // Write annotations to file
                                    let formatted = state.format_annotations_for_export();
                                    match std::fs::write(&filename, &formatted) {
                                        Ok(_) => {
                                            active_modal = None;
                                        }
                                        Err(e) => {
                                            // Set error message on the modal
                                            if let Some(ref mut modal) = active_modal {
                                                if let ModalContent::Annotations {
                                                    error_message,
                                                    export_input,
                                                    ..
                                                } = &mut modal.content
                                                {
                                                    *error_message =
                                                        Some(format!("Failed to write: {}", e));
                                                    *export_input = None; // Close input, keep modal open
                                                }
                                            }
                                        }
                                    }
                                }
                                ModalResult::SessionSelected {
                                    session: selected,
                                    action,
                                } => {
                                    chat.bind(selected);
                                    active_modal = match action {
                                        SessionAction::Select => None,
                                        SessionAction::Open => {
                                            chat.open();
                                            None
                                        }
                                        SessionAction::Send(text) => {
                                            Some(send_review(chat.attach().session, text))
                                        }
                                    };
                                }
                                ModalResult::JumpToLine {
                                    file_index,
                                    line_no,
                                    panel,
                                    focus_diff,
                                } => {
                                    state.reveal_file(file_index);
                                    state.select_file(file_index);
                                    if focus_diff {
                                        state.focused_panel = FocusedPanel::DiffView;
                                    }
                                    let height = term_height.saturating_sub(5).max(1) as usize;
                                    ensure_sidebar_visible(&mut state, height);
                                    if let Some(row) = find_sbs_index_for_line(
                                        state.side_by_side_ref(),
                                        panel,
                                        line_no,
                                    ) {
                                        state.viewport.top = row;
                                        state.place_cursor_at(row);
                                    }
                                    active_modal = None;
                                }
                                ModalResult::Dismissed => {
                                    active_modal = None;
                                }
                            }
                        }
                    }
                }
                Event::Mouse(_) if !options.mouse => {}
                Event::Mouse(mouse) if active_modal.is_some() => {
                    if let Some(ref mut modal) = active_modal {
                        let term_size = terminal.size()?;
                        modal.handle_mouse(mouse, term_size.width, term_size.height);
                    }
                }
                Event::Mouse(mouse) if active_modal.is_none() => {
                    let term_size = terminal.size()?;
                    let footer_height = 1u16;
                    let header_height = if state.stacked_mode { 1u16 } else { 0u16 };
                    let sidebar_width = if state.show_sidebar {
                        (term_size.width / 4).clamp(20, 35)
                    } else {
                        0u16
                    };
                    let tree_width = sidebar_width.saturating_sub(1);

                    // For new/deleted files the renderer uses a single full-width panel,
                    // so override diff_fullscreen so PanelLayout matches.
                    let effective_fullscreen = if !state.file_diffs.is_empty() {
                        let d = &state.file_diffs[state.current_file];
                        if d.old_content.is_empty() && !d.new_content.is_empty() {
                            DiffFullscreen::NewOnly
                        } else if !d.old_content.is_empty() && d.new_content.is_empty() {
                            DiffFullscreen::OldOnly
                        } else {
                            state.diff_fullscreen
                        }
                    } else {
                        state.diff_fullscreen
                    };

                    match mouse.kind {
                        MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                            state.pending_key = PendingKey::None;
                            if let Some(editor) = annotation_editor.as_ref() {
                                // Click-outside saves local notes, never an immediate draft.
                                if editor.send_immediately {
                                    continue;
                                }
                                let inside = state
                                    .editor_rect
                                    .map(|r| {
                                        mouse.column >= r.x
                                            && mouse.column < r.x + r.width
                                            && mouse.row >= r.y
                                            && mouse.row < r.y + r.height
                                    })
                                    .unwrap_or(false);
                                if !inside {
                                    if editor.is_empty() {
                                        if let Some(id) = editor.id {
                                            state.remove_annotation(id);
                                        }
                                    } else if let Some(id) = editor.id {
                                        state.update_annotation(id, editor.content());
                                    } else {
                                        state.add_annotation(
                                            editor.filename.clone(),
                                            editor.target,
                                            editor.content(),
                                            editor.created_at(),
                                        );
                                    }
                                    annotation_editor = None;
                                }
                                continue;
                            }
                            // Click on an existing annotation overlay → open inline editor for it.
                            let hit_annotation =
                                state.annotation_rects.iter().find_map(|(id, r)| {
                                    if mouse.column >= r.x
                                        && mouse.column < r.x + r.width
                                        && mouse.row >= r.y
                                        && mouse.row < r.y + r.height
                                    {
                                        Some(*id)
                                    } else {
                                        None
                                    }
                                });
                            if let Some(id) = hit_annotation {
                                if let Some(ann) = state.get_annotation_by_id(id) {
                                    let new_editor =
                                        AnnotationEditor::new(ann.filename.clone(), ann.target)
                                            .with_existing(ann.id, &ann.content, ann.created_at);
                                    annotation_editor = Some(new_editor);
                                }
                                continue;
                            }
                            // Check for stacked mode header arrow clicks
                            if state.stacked_mode && mouse.row < header_height {
                                // Left arrow click (first 4 columns to cover " < ")
                                if mouse.column < 4 && state.current_commit_index > 0 {
                                    let new_index = state.current_commit_index - 1;
                                    navigate_stacked_commit(
                                        &mut state, new_index, &options, backend,
                                    );
                                }
                                // Right arrow click (last 4 columns to cover " > ")
                                else if mouse.column >= term_size.width.saturating_sub(4)
                                    && state.current_commit_index
                                        < state.stacked_commits.len().saturating_sub(1)
                                {
                                    let new_index = state.current_commit_index + 1;
                                    navigate_stacked_commit(
                                        &mut state, new_index, &options, backend,
                                    );
                                }
                            } else if state.show_sidebar
                                && mouse.column < tree_width
                                && mouse.row >= header_height
                                && mouse.row < term_size.height.saturating_sub(footer_height)
                            {
                                state.clear_selection(); // Clear selection when clicking sidebar
                                let clicked_row = (mouse.row.saturating_sub(header_height + 1))
                                    as usize
                                    + state.sidebar_scroll;
                                if clicked_row < state.sidebar_visible_len() {
                                    let item = state.sidebar_item_at_visible(clicked_row).cloned();
                                    if let Some(item) = item {
                                        state.sidebar_selected = clicked_row;
                                        match item {
                                            SidebarItem::File { file_index, .. } => {
                                                state.focused_panel = FocusedPanel::DiffView;
                                                state.select_file(file_index);
                                            }
                                            SidebarItem::Directory { path, .. } => {
                                                state.focused_panel = FocusedPanel::Sidebar;
                                                state.toggle_directory(&path);
                                                let visible_height =
                                                    term_size.height.saturating_sub(5) as usize;
                                                if state.sidebar_selected < state.sidebar_scroll {
                                                    state.sidebar_scroll = state.sidebar_selected;
                                                } else if state.sidebar_selected
                                                    >= state.sidebar_scroll + visible_height
                                                {
                                                    state.sidebar_scroll = state
                                                        .sidebar_selected
                                                        .saturating_sub(visible_height)
                                                        + 1;
                                                }
                                            }
                                        }
                                    }
                                }
                            } else if mouse.column >= sidebar_width
                                && mouse.row >= header_height
                                && mouse.row < term_size.height.saturating_sub(footer_height)
                                && !state.file_diffs.is_empty()
                            {
                                state.focused_panel = FocusedPanel::DiffView;
                                // Any new click in the diff area clears the previous selection
                                state.clear_selection();

                                // Calculate layout for selection
                                let layout = PanelLayout::calculate(
                                    term_size.width,
                                    sidebar_width,
                                    state.show_sidebar,
                                    effective_fullscreen,
                                );

                                if let Some(panel) = layout.panel_at_x(mouse.column) {
                                    let is_gutter = layout.is_in_gutter(mouse.column, panel);
                                    let content_start_y = header_height + 1;

                                    // Coordinate calculation accounting for context lines and annotations
                                    if mouse.row >= content_start_y {
                                        let rel_y = (mouse.row - content_start_y) as usize;

                                        // Skip clicks on sticky context lines
                                        if rel_y < state.content_row_offset {
                                            continue;
                                        }
                                        let content_y = rel_y - state.content_row_offset;
                                        // Adjust for inline annotation overlay gaps
                                        let adjusted_y =
                                            match state.adjust_for_overlay_gaps(content_y) {
                                                Some(y) => y,
                                                None => continue, // Clicked inside an annotation overlay
                                            };
                                        let line = state.viewport.top + adjusted_y;
                                        let sbs_len = state.side_by_side_ref().len();
                                        if line >= sbs_len {
                                            continue;
                                        }

                                        let panel_x = match panel {
                                            DiffPanelFocus::Old => layout.old_panel_x,
                                            DiffPanelFocus::New => layout.new_panel_x,
                                            DiffPanelFocus::None => 0,
                                        };

                                        let content_offset = layout.content_x_offset(panel);
                                        let rel_x = mouse.column.saturating_sub(panel_x);
                                        let column = if rel_x >= content_offset {
                                            (rel_x - content_offset + state.h_scroll) as usize
                                        } else {
                                            0
                                        };

                                        let mode = if is_gutter {
                                            SelectionMode::Line
                                        } else {
                                            SelectionMode::Character
                                        };
                                        let pos = CursorPosition { line, column };
                                        state.place_cursor_at(line);
                                        state.start_selection(panel, pos, mode);
                                    }
                                }
                            } else if mouse.column >= sidebar_width {
                                state.focused_panel = FocusedPanel::DiffView;
                            }
                        }
                        MouseEventKind::Drag(crossterm::event::MouseButton::Left) => {
                            if state.is_dragging && !state.file_diffs.is_empty() {
                                let panel = state.selection.panel;
                                if panel != DiffPanelFocus::None {
                                    let content_start_y = header_height + 1;

                                    if mouse.row >= content_start_y {
                                        let layout = PanelLayout::calculate(
                                            term_size.width,
                                            sidebar_width,
                                            state.show_sidebar,
                                            effective_fullscreen,
                                        );

                                        let rel_y = (mouse.row - content_start_y) as usize;
                                        // Account for sticky context lines
                                        let content_y =
                                            rel_y.saturating_sub(state.content_row_offset);
                                        // Adjust for inline annotation overlay gaps (clamped for drag)
                                        let adjusted_y =
                                            state.adjust_for_overlay_gaps_clamped(content_y);
                                        let line = state.viewport.top + adjusted_y;
                                        // Clamp to valid side_by_side range
                                        let sbs_len = state.side_by_side_ref().len();
                                        let line = line.min(sbs_len.saturating_sub(1));

                                        let panel_x = match panel {
                                            DiffPanelFocus::Old => layout.old_panel_x,
                                            DiffPanelFocus::New => layout.new_panel_x,
                                            DiffPanelFocus::None => 0,
                                        };

                                        let content_offset = layout.content_x_offset(panel);
                                        let rel_x = mouse.column.saturating_sub(panel_x);
                                        let column = if rel_x >= content_offset {
                                            (rel_x - content_offset + state.h_scroll) as usize
                                        } else {
                                            0
                                        };

                                        let pos = CursorPosition { line, column };
                                        state.extend_selection(pos);
                                    }
                                }
                            }
                        }
                        MouseEventKind::Up(crossterm::event::MouseButton::Left) => {
                            state.end_drag();
                        }
                        MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                            // Coalesce consecutive scroll events to handle fast scrolling.
                            // Non-scroll events are preserved in pending_events queue.
                            let mut scroll_delta: i32 = match mouse.kind {
                                MouseEventKind::ScrollDown => 3,
                                MouseEventKind::ScrollUp => -3,
                                _ => 0,
                            };

                            // Coalesce scroll events, but preserve non-scroll events
                            while event::poll(Duration::from_millis(0))? {
                                let next_event = event::read()?;
                                match &next_event {
                                    Event::Mouse(m) => match m.kind {
                                        MouseEventKind::ScrollDown => scroll_delta += 3,
                                        MouseEventKind::ScrollUp => scroll_delta -= 3,
                                        _ => {
                                            // Non-scroll mouse event - queue for processing
                                            pending_events.push_back(next_event);
                                            break;
                                        }
                                    },
                                    _ => {
                                        // Non-mouse event - queue for processing
                                        pending_events.push_back(next_event);
                                        break;
                                    }
                                }
                            }

                            // Apply the accumulated scroll delta
                            let in_sidebar = state.show_sidebar
                                && mouse.column < tree_width
                                && mouse.row < term_size.height.saturating_sub(footer_height);
                            let in_diff = mouse.column >= tree_width
                                && mouse.row < term_size.height.saturating_sub(footer_height);

                            if in_sidebar {
                                let max_sidebar_scroll =
                                    state.sidebar_visible_len().saturating_sub(1);
                                if scroll_delta > 0 {
                                    state.sidebar_scroll = (state.sidebar_scroll
                                        + scroll_delta as usize)
                                        .min(max_sidebar_scroll);
                                } else {
                                    state.sidebar_scroll = state
                                        .sidebar_scroll
                                        .saturating_sub((-scroll_delta) as usize);
                                }
                            } else if in_diff {
                                state.scroll_by(scroll_delta as isize);
                            }
                        }
                        MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => {
                            // Coalesce consecutive horizontal scroll events
                            let mut h_scroll_delta: i32 = match mouse.kind {
                                MouseEventKind::ScrollRight => 4,
                                MouseEventKind::ScrollLeft => -4,
                                _ => 0,
                            };

                            // Coalesce horizontal scroll events
                            while event::poll(Duration::from_millis(0))? {
                                let next_event = event::read()?;
                                match &next_event {
                                    Event::Mouse(m) => match m.kind {
                                        MouseEventKind::ScrollRight => h_scroll_delta += 4,
                                        MouseEventKind::ScrollLeft => h_scroll_delta -= 4,
                                        _ => {
                                            pending_events.push_back(next_event);
                                            break;
                                        }
                                    },
                                    _ => {
                                        pending_events.push_back(next_event);
                                        break;
                                    }
                                }
                            }

                            // Apply the accumulated horizontal scroll delta
                            let in_sidebar = state.show_sidebar
                                && mouse.column < tree_width
                                && mouse.row < term_size.height.saturating_sub(footer_height);
                            let in_diff = mouse.column >= tree_width
                                && mouse.row < term_size.height.saturating_sub(footer_height);

                            if in_sidebar {
                                if h_scroll_delta > 0 {
                                    state.sidebar_h_scroll = state
                                        .sidebar_h_scroll
                                        .saturating_add(h_scroll_delta as u16);
                                    clamp_sidebar_h_scroll(&mut state, term_size.width);
                                } else {
                                    state.sidebar_h_scroll = state
                                        .sidebar_h_scroll
                                        .saturating_sub((-h_scroll_delta) as u16);
                                }
                            } else if in_diff {
                                if state.settings.wrap {
                                    state.h_scroll = 0;
                                } else if h_scroll_delta > 0 {
                                    state.h_scroll =
                                        state.h_scroll.saturating_add(h_scroll_delta as u16);
                                    clamp_h_scroll(&mut state, term_size.width);
                                } else {
                                    state.h_scroll =
                                        state.h_scroll.saturating_sub((-h_scroll_delta) as u16);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Event::Key(key) if key.kind == KeyEventKind::Press && active_modal.is_none() => {
                    state.show_selection_tooltip = false;
                    match handle_navigation_chord(&mut state, key, visible_height) {
                        Chord::FindLines => {
                            let search = GlobalSearchState::lines(
                                &state.file_diffs,
                                &state.settings,
                                cwd_prefix,
                            );
                            active_modal = Some(Modal::global_search("行", search));
                            continue;
                        }
                        Chord::Consumed => continue,
                        Chord::Unhandled => {}
                    }
                    match key.code {
                        KeyCode::Esc | KeyCode::Char('c')
                            if (key.code == KeyCode::Esc
                                || key.modifiers.contains(KeyModifiers::CONTROL))
                                && state.selection.is_active() =>
                        {
                            // First priority: clear selection
                            state.clear_selection();
                        }
                        KeyCode::Esc | KeyCode::Char('c')
                            if (key.code == KeyCode::Esc
                                || key.modifiers.contains(KeyModifiers::CONTROL))
                                && state.search_state.has_query() =>
                        {
                            state.search_state.clear();
                            state.mark_search_dirty();
                        }
                        KeyCode::Char('q') => {
                            print_annotations_on_exit = !state.annotations.is_empty();
                            break 'main;
                        }
                        KeyCode::Esc => break 'main,
                        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            break 'main
                        }
                        KeyCode::Char('1') => {
                            state.focused_panel = FocusedPanel::Sidebar;
                            state.show_sidebar = true;
                            if !matches!(
                                state.sidebar_item_at_visible(state.sidebar_selected),
                                Some(SidebarItem::File { .. })
                            ) {
                                if let Some(idx) = state.sidebar_visible.iter().position(|idx| {
                                    matches!(state.sidebar_items[*idx], SidebarItem::File { .. })
                                }) {
                                    state.sidebar_selected = idx;
                                }
                            }
                        }
                        KeyCode::Char('2') => {
                            state.focused_panel = FocusedPanel::DiffView;
                        }
                        KeyCode::Tab => {
                            state.show_sidebar = !state.show_sidebar;
                            if !state.show_sidebar {
                                state.focused_panel = FocusedPanel::DiffView;
                            }
                        }
                        KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            if !state.file_diffs.is_empty() {
                                let mut next = state.sidebar_selected + 1;
                                while next < state.sidebar_visible_len() {
                                    if let Some(SidebarItem::File { file_index, .. }) =
                                        state.sidebar_item_at_visible(next).cloned()
                                    {
                                        state.sidebar_selected = next;
                                        state.select_file(file_index);
                                        let visible_height =
                                            terminal.size()?.height.saturating_sub(5) as usize;
                                        ensure_sidebar_visible(&mut state, visible_height);
                                        break;
                                    }
                                    next += 1;
                                }
                            }
                        }
                        KeyCode::Char('k') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            if !state.file_diffs.is_empty() && state.sidebar_selected > 0 {
                                let mut prev = state.sidebar_selected - 1;
                                loop {
                                    if let Some(SidebarItem::File { file_index, .. }) =
                                        state.sidebar_item_at_visible(prev).cloned()
                                    {
                                        state.sidebar_selected = prev;
                                        state.select_file(file_index);
                                        let visible_height =
                                            terminal.size()?.height.saturating_sub(5) as usize;
                                        ensure_sidebar_visible(&mut state, visible_height);
                                        break;
                                    }
                                    if prev == 0 {
                                        break;
                                    }
                                    prev -= 1;
                                }
                            }
                        }
                        // Stacked mode: navigate to next commit
                        KeyCode::Char('l') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            if state.stacked_mode
                                && state.current_commit_index < state.stacked_commits.len() - 1
                            {
                                let new_index = state.current_commit_index + 1;
                                navigate_stacked_commit(&mut state, new_index, &options, backend);
                            }
                        }
                        // Stacked mode: navigate to previous commit
                        KeyCode::Char('h') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            if state.stacked_mode && state.current_commit_index > 0 {
                                let new_index = state.current_commit_index - 1;
                                navigate_stacked_commit(&mut state, new_index, &options, backend);
                            }
                        }
                        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            state.scroll_by((visible_height / 2) as isize);
                        }
                        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            state.scroll_by(-((visible_height / 2) as isize));
                        }
                        KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            if !state.file_diffs.is_empty() {
                                let items: Vec<FilePickerItem> = state
                                    .file_diffs
                                    .iter()
                                    .enumerate()
                                    .map(|(i, diff)| {
                                        let status = match diff.status {
                                            FileStatus::Added => ModalFileStatus::Added,
                                            FileStatus::Modified => ModalFileStatus::Modified,
                                            FileStatus::Deleted => ModalFileStatus::Deleted,
                                        };
                                        FilePickerItem {
                                            name: diff.filename.clone(),
                                            file_index: i,
                                            status,
                                        }
                                    })
                                    .collect();
                                active_modal = Some(Modal::file_picker("Find File", items));
                            }
                        }
                        KeyCode::Char(']') => {
                            if !state.file_diffs.is_empty() {
                                let diff = &state.file_diffs[state.current_file];
                                if !diff.new_content.is_empty() {
                                    state.diff_fullscreen = match state.diff_fullscreen {
                                        DiffFullscreen::NewOnly => DiffFullscreen::None,
                                        _ => DiffFullscreen::NewOnly,
                                    };
                                    state.mark_search_dirty();
                                }
                            }
                        }
                        KeyCode::Char('[') => {
                            if !state.file_diffs.is_empty() {
                                let diff = &state.file_diffs[state.current_file];
                                if !diff.old_content.is_empty() {
                                    state.diff_fullscreen = match state.diff_fullscreen {
                                        DiffFullscreen::OldOnly => DiffFullscreen::None,
                                        _ => DiffFullscreen::OldOnly,
                                    };
                                    state.mark_search_dirty();
                                }
                            }
                        }
                        KeyCode::Char('=') => {
                            state.diff_fullscreen = DiffFullscreen::None;
                            state.mark_search_dirty();
                        }
                        KeyCode::Down
                            if state.search_state.has_query()
                                && state.focused_panel == FocusedPanel::DiffView =>
                        {
                            if let Some(line) = state.search_state.find_next() {
                                state.move_cursor_to(line);
                            }
                        }
                        KeyCode::Up
                            if state.search_state.has_query()
                                && state.focused_panel == FocusedPanel::DiffView =>
                        {
                            if let Some(line) = state.search_state.find_prev() {
                                state.move_cursor_to(line);
                            }
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            if state.focused_panel == FocusedPanel::Sidebar {
                                if state.sidebar_selected + 1 < state.sidebar_visible_len() {
                                    state.sidebar_selected += 1;
                                }
                                let visible_height =
                                    terminal.size()?.height.saturating_sub(5) as usize;
                                ensure_sidebar_visible(&mut state, visible_height);
                            } else {
                                state.move_cursor(1);
                            }
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            if state.focused_panel == FocusedPanel::Sidebar {
                                if state.sidebar_selected > 0 {
                                    state.sidebar_selected =
                                        state.sidebar_selected.saturating_sub(1);
                                }
                                let visible_height =
                                    terminal.size()?.height.saturating_sub(5) as usize;
                                ensure_sidebar_visible(&mut state, visible_height);
                            } else {
                                state.move_cursor(-1);
                            }
                        }
                        KeyCode::Char('w') => {
                            if pr_info.is_some() {
                                // PR mode doesn't support watching
                            } else {
                                state.watching = !state.watching;
                                if state.watching {
                                    if let Some((handle, rx)) = setup_watcher() {
                                        _watch_handle = Some(handle);
                                        watch_rx = Some(rx);
                                    } else {
                                        state.watching = false;
                                    }
                                } else {
                                    _watch_handle = None;
                                    watch_rx = None;
                                }
                            }
                        }
                        KeyCode::Char('h') | KeyCode::Left => {
                            if state.focused_panel == FocusedPanel::DiffView && !state.settings.wrap
                            {
                                state.h_scroll = state.h_scroll.saturating_sub(4);
                            } else if state.focused_panel == FocusedPanel::Sidebar {
                                state.sidebar_h_scroll = state.sidebar_h_scroll.saturating_sub(4);
                            }
                        }
                        KeyCode::Char('l') | KeyCode::Right => {
                            let term_width = terminal.size()?.width;
                            if state.focused_panel == FocusedPanel::DiffView && !state.settings.wrap
                            {
                                state.h_scroll = state.h_scroll.saturating_add(4);
                                clamp_h_scroll(&mut state, term_width);
                            } else if state.focused_panel == FocusedPanel::Sidebar {
                                state.sidebar_h_scroll = state.sidebar_h_scroll.saturating_add(4);
                                clamp_sidebar_h_scroll(&mut state, term_width);
                            }
                        }
                        KeyCode::Enter => {
                            if state.focused_panel == FocusedPanel::Sidebar
                                && state.sidebar_selected < state.sidebar_visible_len()
                            {
                                if let Some(item) = state
                                    .sidebar_item_at_visible(state.sidebar_selected)
                                    .cloned()
                                {
                                    match item {
                                        SidebarItem::File { file_index, .. } => {
                                            state.select_file(file_index);
                                            state.focused_panel = FocusedPanel::DiffView;
                                        }
                                        SidebarItem::Directory { path, .. } => {
                                            state.toggle_directory(&path);
                                            let visible_height =
                                                terminal.size()?.height.saturating_sub(5) as usize;
                                            if state.sidebar_selected < state.sidebar_scroll {
                                                state.sidebar_scroll = state.sidebar_selected;
                                            } else if state.sidebar_selected
                                                >= state.sidebar_scroll + visible_height
                                            {
                                                state.sidebar_scroll = state
                                                    .sidebar_selected
                                                    .saturating_sub(visible_height)
                                                    + 1;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        KeyCode::PageDown => {
                            state.scroll_by(20);
                        }
                        KeyCode::PageUp => {
                            state.scroll_by(-20);
                        }
                        KeyCode::Char(c @ ('m' | 'M'))
                            if matches!(
                                key.modifiers,
                                KeyModifiers::NONE | KeyModifiers::SHIFT
                            ) =>
                        {
                            state.move_hunk(c == 'm');
                        }
                        KeyCode::Char(c @ ('i' | 'I')) => {
                            if let Some(target) = state.annotation_target() {
                                state.clear_selection();
                                let filename =
                                    state.file_diffs[state.current_file].filename.clone();
                                let mut editor = AnnotationEditor::new(filename, target);
                                editor.send_immediately = c == 'I';
                                annotation_editor = Some(editor);
                                queued_at = None;
                            }
                        }
                        KeyCode::Char('a') => {
                            // Open annotations menu
                            if !state.annotations.is_empty() {
                                let mut sorted_annotations = state.annotations.clone();
                                sorted_annotations.sort_by_key(|a| a.created_at);
                                let items: Vec<String> = sorted_annotations
                                    .iter()
                                    .map(format_annotation_preview)
                                    .collect();
                                active_modal = Some(Modal::annotations(
                                    "Annotations",
                                    items,
                                    sorted_annotations,
                                ));
                            }
                        }
                        KeyCode::Char('r') => {
                            state.needs_reload = true;
                        }
                        KeyCode::Char('S') => {
                            queued_at = None;
                            active_modal = Some(pick_session(SessionAction::Select));
                        }
                        KeyCode::Char('s') if key.modifiers.is_empty() => {
                            queued_at = None;
                            active_modal = Some(if state.annotations.is_empty() {
                                Modal::info("OpenCode", "No annotations to send.")
                            } else {
                                send_review(
                                    chat.attach().session,
                                    state.format_annotations_for_export(),
                                )
                            });
                        }
                        KeyCode::Char('y') => {
                            if !state.file_diffs.is_empty() {
                                // If selection is active, copy selected text
                                if state.selection.is_active() {
                                    state.ensure_cache();
                                    let side_by_side = state.side_by_side_ref();
                                    if let Some(text) =
                                        extract_selected_text(&state.selection, side_by_side)
                                    {
                                        if let Ok(mut clipboard) = arboard::Clipboard::new() {
                                            let _ = clipboard.set_text(&text);
                                        }
                                    }
                                    state.clear_selection();
                                } else {
                                    // Otherwise copy filename
                                    if let Ok(mut clipboard) = arboard::Clipboard::new() {
                                        let _ = clipboard.set_text(
                                            &state.file_diffs[state.current_file].filename,
                                        );
                                    }
                                }
                            }
                        }
                        KeyCode::Char('e') if key.modifiers.is_empty() => {
                            queued_at = None;
                            if !chat.open() {
                                active_modal = Some(pick_session(SessionAction::Open));
                            }
                        }
                        KeyCode::Char('o') => {
                            if let Some(ref pr) = pr_info {
                                if !state.file_diffs.is_empty() {
                                    let filename = &state.file_diffs[state.current_file].filename;
                                    let file_url = format!(
                                        "https://github.com/{}/{}/pull/{}/files#diff-{}",
                                        pr.repo_owner,
                                        pr.repo_name,
                                        pr.number,
                                        generate_file_anchor(filename)
                                    );
                                    let _ = open_url(&file_url);
                                }
                            }
                        }
                        KeyCode::Char('G') => {
                            let last = state.total_lines().saturating_sub(1);
                            state.move_cursor_to(last);
                        }
                        KeyCode::Char('/') => {
                            // In-file incremental search (existing behavior).
                            state.search_state.start_forward();
                            state.mark_search_dirty();
                        }
                        KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                            // Global telescope-style search across all files.
                            let gs = GlobalSearchState::build(&state.file_diffs, &state.settings);
                            active_modal = Some(Modal::global_search("Search", gs));
                        }
                        KeyCode::Char('n')
                            if key.modifiers.is_empty() && state.search_state.has_query() =>
                        {
                            if let Some(line) = state.search_state.find_next() {
                                state.move_cursor_to(line);
                            }
                        }
                        KeyCode::Char('N') if state.search_state.has_query() => {
                            if let Some(line) = state.search_state.find_prev() {
                                state.move_cursor_to(line);
                            }
                        }
                        KeyCode::Char('?') => {
                            active_modal = Some(Modal::keybindings(
                                "Keybindings",
                                vec![
                                    KeyBindSection {
                                        title: "Global",
                                        bindings: vec![
                                            KeyBind {
                                                key: "q",
                                                description: "Quit and print annotations, if any",
                                            },
                                            KeyBind {
                                                key: "esc",
                                                description: "Clear selection / search, or quit without output",
                                            },
                                            KeyBind {
                                                key: "tab",
                                                description: "Toggle sidebar",
                                            },
                                            KeyBind {
                                                key: "1/2 or ctrl+w h/l",
                                                description: "Focus sidebar / diff",
                                            },
                                            KeyBind {
                                                key: "ctrl+j / ctrl+k",
                                                description: "Next / previous file",
                                            },
                                            KeyBind {
                                                key: "ctrl+d / ctrl+u",
                                                description: "Scroll half page down / up",
                                            },
                                            KeyBind {
                                                key: "ctrl+p",
                                                description: "Open file picker",
                                            },
                                            KeyBind {
                                                key: "r",
                                                description: "Refresh diff / PR",
                                            },
                                            KeyBind {
                                                key: "y",
                                                description: "Copy current filename",
                                            },
                                            KeyBind {
                                                key: "e",
                                                description: "打开会话聊天（按两次 Esc 返回）",
                                            },
                                            KeyBind {
                                                key: "o",
                                                description: "Open file in browser (PR mode)",
                                            },
                                            KeyBind {
                                                key: "ctrl+l / ctrl+h",
                                                description: "Next / prev commit (stacked)",
                                            },
                                            KeyBind {
                                                key: "?",
                                                description: "Show keybindings",
                                            },
                                        ],
                                    },
                                    KeyBindSection {
                                        title: "Sidebar",
                                        bindings: vec![
                                            KeyBind {
                                                key: "j/k or up/down",
                                                description: "Navigate files",
                                            },
                                            KeyBind {
                                                key: "h/l or left/right",
                                                description: "Scroll horizontally",
                                            },
                                            KeyBind {
                                                key: "enter",
                                                description:
                                                    "Open file in diff view / toggle directory",
                                            },
                                        ],
                                    },
                                    KeyBindSection {
                                        title: "Diff View",
                                        bindings: vec![
                                            KeyBind {
                                                key: "j/k or up/down",
                                                description: "Move the reading cursor",
                                            },
                                            KeyBind {
                                                key: "h/l or left/right",
                                                description: "Scroll horizontally",
                                            },
                                        KeyBind {
                                            key: "w",
                                            description: "Toggle watch mode",
                                        },
                                            KeyBind {
                                                key: "gg / G",
                                                description: "Scroll to top / bottom",
                                            },
                                            KeyBind {
                                                key: "m / M",
                                                description: "Focus next / previous hunk",
                                            },
                                            KeyBind {
                                                key: "pageup / pagedown",
                                                description: "Scroll by page",
                                            },
                                            KeyBind {
                                                key: "]",
                                                description: "Toggle new panel fullscreen",
                                            },
                                            KeyBind {
                                                key: "[",
                                                description: "Toggle old panel fullscreen",
                                            },
                                            KeyBind {
                                                key: "=",
                                                description: "Reset fullscreen to side-by-side",
                                            },
                                        ],
                                    },
                                    KeyBindSection {
                                        title: "Search",
                                        bindings: vec![
                                            KeyBind {
                                                key: "/",
                                                description: "In-file incremental search",
                                            },
                                            KeyBind {
                                                key: "space f l",
                                                description: "Find in New (i insert, A prepend)",
                                            },
                                            KeyBind {
                                                key: "ctrl+f",
                                                description: "Global fuzzy search (all files, with preview)",
                                            },
                                            KeyBind {
                                                key: "n or down",
                                                description: "Next match (in-file)",
                                            },
                                            KeyBind {
                                                key: "N or up",
                                                description: "Previous match (in-file)",
                                            },
                                            KeyBind {
                                                key: "ctrl+c or esc",
                                                description: "Cancel search",
                                            },
                                        ],
                                    },
                                    KeyBindSection {
                                        title: "Selection & Annotations",
                                        bindings: vec![
                                            KeyBind {
                                                key: "y",
                                                description: "Copy selection (or filename)",
                                            },
                                            KeyBind {
                                                key: "i",
                                                description: "Save a note on the focused hunk",
                                            },
                                            KeyBind {
                                                key: "I",
                                                description: "Send a hunk comment to OpenCode",
                                            },
                                            KeyBind {
                                                key: "a",
                                                description: "Manage saved annotations",
                                            },
                                            KeyBind {
                                                key: "s",
                                                description: "Send all saved notes to OpenCode",
                                            },
                                            KeyBind {
                                                key: "S",
                                                description: "选择或切换 OpenCode 会话",
                                            },
                                        ],
                                    },
                                ],
                            ));
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }

    leave_tui(terminal.backend_mut(), options.mouse)?;

    if print_annotations_on_exit {
        let formatted = state.format_annotations_for_export();
        let stdout = io::stdout();
        let mut handle = stdout.lock();
        handle.write_all(formatted.as_bytes())?;
        handle.write_all(b"\n")?;
    }

    Ok(())
}

fn open_url(url: &str) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(url).spawn()?;
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open").arg(url).spawn()?;
    }
    #[cfg(target_os = "windows")]
    {
        std::process::Command::new("cmd")
            .args(["/C", "start", url])
            .spawn()?;
    }
    Ok(())
}

fn generate_file_anchor(filename: &str) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(filename.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_chords_preserve_tree_cursor_and_open_diff() {
        let files = ["a.txt", "b.txt"].map(|name| FileDiff {
            filename: name.into(),
            old_content: "before\nsame\nold\n".into(),
            new_content: "after\nsame\nnew\n".into(),
            status: FileStatus::Modified,
            is_binary: false,
        });
        let comparison = DiffComparison {
            base: "HEAD".into(),
            target: "working tree".into(),
        };
        let mut state = AppState::new((files.into(), comparison), Some("a.txt"));
        state.show_sidebar = false;
        state.sidebar_selected = 1;
        state.viewport.top = 1;
        state.viewport.cursor = 2;
        state.focused_hunk = Some(1);

        let prefix = event::KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL);
        let plain = |c| event::KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        let press = |state: &mut AppState, key| handle_navigation_chord(state, key, 10);
        for (key, panel) in [('h', FocusedPanel::Sidebar), ('l', FocusedPanel::DiffView)] {
            assert_eq!(press(&mut state, prefix), Chord::Consumed);
            assert_eq!(press(&mut state, plain(key)), Chord::Consumed);
            assert!(state.show_sidebar && state.focused_panel == panel);
            assert_eq!((state.current_file, state.sidebar_selected), (0, 1));
            assert_eq!((state.viewport.top, state.viewport.cursor), (1, 2));
            assert_eq!(state.focused_hunk, Some(1));
        }
        assert_eq!(press(&mut state, prefix), Chord::Consumed);
        let esc = event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(press(&mut state, esc), Chord::Consumed);
        for key in ['h', 'w'] {
            assert_eq!(press(&mut state, plain(key)), Chord::Unhandled);
        }
    }

    #[test]
    fn line_search_requires_the_complete_chord() {
        let comparison = DiffComparison {
            base: "HEAD".into(),
            target: "working tree".into(),
        };
        let mut state = AppState::new((vec![], comparison), None);
        let mut press = |code| {
            let key = event::KeyEvent::new(code, KeyModifiers::NONE);
            handle_navigation_chord(&mut state, key, 10)
        };
        for (last, expected) in [
            (KeyCode::Esc, Chord::Consumed),
            (KeyCode::Char('q'), Chord::Consumed),
            (KeyCode::Char('l'), Chord::FindLines),
        ] {
            assert_eq!(press(KeyCode::Char(' ')), Chord::Consumed);
            assert_eq!(press(KeyCode::Char('f')), Chord::Consumed);
            assert_eq!(press(last), expected);
            assert_eq!(press(KeyCode::Char('l')), Chord::Unhandled);
        }
    }
}
