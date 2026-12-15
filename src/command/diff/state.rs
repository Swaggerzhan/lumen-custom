use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::ops::Range;
use std::time::SystemTime;

use tree_sitter::{Parser, Tree};

use crate::command::diff::context::get_language_context;
use crate::command::diff::diff_algo::{compute_side_by_side, count_added_removed, find_hunk_starts};
use crate::command::diff::highlight::FileHighlighter;

use crate::command::diff::search::SearchState;
use crate::command::diff::types::{
    build_file_tree, ChangeType, CursorPosition, DiffComparison, DiffFullscreen, DiffLine,
    DiffPanelFocus, DiffViewSettings, FileDiff, FocusedPanel, Selection, SelectionMode,
    SidebarItem,
};
use crate::vcs::StackedCommitInfo;

#[derive(Default, Clone, Copy, PartialEq)]
pub enum PendingKey {
    #[default]
    None,
    G,
    Window,
    Space,
    SpaceF,
}

fn sidebar_item_path(item: &SidebarItem) -> &str {
    match item {
        SidebarItem::Directory { path, .. } => path,
        SidebarItem::File { path, .. } => path,
    }
}

fn is_child_path(path: &str, parent: &str) -> bool {
    if parent.is_empty() {
        return false;
    }
    path.starts_with(&format!("{}/", parent))
}

fn build_sidebar_visible_indices(
    items: &[SidebarItem],
    collapsed_dirs: &HashSet<String>,
) -> Vec<usize> {
    let mut visible = Vec::new();
    let mut collapsed_stack: Vec<String> = Vec::new();

    for (idx, item) in items.iter().enumerate() {
        let path = sidebar_item_path(item);
        while let Some(last) = collapsed_stack.last() {
            if is_child_path(path, last) {
                break;
            }
            collapsed_stack.pop();
        }

        if let Some(last) = collapsed_stack.last() {
            if is_child_path(path, last) {
                continue;
            }
        }

        visible.push(idx);

        if let SidebarItem::Directory { path, .. } = item {
            if collapsed_dirs.contains(path) {
                collapsed_stack.push(path.clone());
            }
        }
    }

    visible
}

#[derive(Clone, Copy)]
pub enum CursorLine {
    New(usize),
    Old(usize),
}

impl std::fmt::Display for CursorLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::New(line) => write!(f, "new L{line}"),
            Self::Old(line) => write!(f, "old L{line}"),
        }
    }
}

/// The focused hunk and the independent reading position when the editor opened.
#[derive(Clone, Copy)]
pub struct AnnotationTarget {
    pub panel: DiffPanelFocus,
    pub start_line: usize,
    pub end_line: usize,
    pub cursor: CursorLine,
}

impl AnnotationTarget {
    fn line_range(panel: DiffPanelFocus, lines: &[DiffLine], cursor: CursorLine) -> Option<Self> {
        let mut numbers = lines.iter().filter_map(|line| line.line_number(panel));
        let start_line = numbers.next()?;
        let end_line = numbers.next_back().unwrap_or(start_line);
        Some(Self {
            panel,
            start_line,
            end_line,
            cursor,
        })
    }
}

/// An annotation attached to a reviewed hunk.
///
/// Annotations allow users to add notes to code changes during review.
/// Each annotation is uniquely identified by its `id`.
#[derive(Clone)]
pub struct Annotation {
    pub id: u64,
    pub filename: String,
    pub comparison: DiffComparison,
    pub target: AnnotationTarget,
    pub content: String,
    pub created_at: SystemTime,
}

impl Annotation {
    /// Format the creation time as HH:MM in local time
    #[cfg(feature = "jj")]
    pub fn format_time(&self) -> String {
        use chrono::{DateTime, Local};
        let datetime: DateTime<Local> = self.created_at.into();
        datetime.format("%H:%M").to_string()
    }

    /// Format the creation time as HH:MM (UTC fallback when chrono unavailable)
    #[cfg(not(feature = "jj"))]
    pub fn format_time(&self) -> String {
        use std::time::UNIX_EPOCH;
        let duration = self.created_at.duration_since(UNIX_EPOCH).unwrap_or_default();
        let secs = duration.as_secs();
        let hours = (secs / 3600) % 24;
        let minutes = (secs / 60) % 60;
        format!("{:02}:{:02}", hours, minutes)
    }

    /// Get a display label for the target type
    pub fn target_label(&self) -> &'static str {
        match self.target.panel {
            DiffPanelFocus::Old => "old",
            _ => "new",
        }
    }

    /// Get the line range display string
    pub fn line_range_display(&self) -> String {
        let AnnotationTarget {
            start_line,
            end_line,
            ..
        } = self.target;
        if start_line == end_line {
            format!("L{start_line}")
        } else {
            format!("L{start_line}-{end_line}")
        }
    }
}

#[derive(Debug, Default)]
pub struct TreeCache {
    pub old_file_trees: HashMap<String, Tree>,
    pub new_file_trees: HashMap<String, Tree>,
}

/// Whole-file marks and footer counts, invalidated with the aligned diff.
#[derive(Default)]
pub struct DiffOverview {
    rows: usize,
    pub marks: Vec<ChangeType>,
    pub added: usize,
    pub removed: usize,
}

impl DiffOverview {
    pub fn update(&mut self, lines: &[DiffLine], height: usize) {
        if self.rows == lines.len() && self.marks.len() == height {
            return;
        }
        *self = Self {
            rows: lines.len(),
            marks: vec![ChangeType::Equal; height],
            ..Self::default()
        };
        for (i, line) in lines.iter().enumerate() {
            match line.change_type {
                ChangeType::Equal => continue,
                ChangeType::Insert => self.added += 1,
                ChangeType::Delete => self.removed += 1,
                ChangeType::Modified => {
                    self.added += 1;
                    self.removed += 1;
                }
            }
            let span = self.project(i..i + 1);
            for mark in &mut self.marks[span] {
                *mark = if *mark == ChangeType::Equal || *mark == line.change_type {
                    line.change_type
                } else {
                    ChangeType::Modified
                };
            }
        }
    }

    /// Change marks cover every cell touched by the changed rows.
    fn project(&self, rows: Range<usize>) -> Range<usize> {
        let height = self.marks.len();
        let end = rows.end.min(self.rows);
        if rows.start >= end || height == 0 {
            return 0..0;
        }
        let first = rows.start * height / self.rows;
        let last = if self.rows > height {
            (end - 1) * height / self.rows + 1
        } else {
            end * height / self.rows
        };
        first..last
    }

    /// Size the viewport independently of its position so crossing a cell
    /// boundary while scrolling cannot make it grow or shrink.
    pub fn scope(&self, visible: Range<usize>) -> Range<usize> {
        let height = self.marks.len();
        let count = visible.end.min(self.rows).saturating_sub(visible.start);
        if count == 0 || height == 0 {
            return 0..0;
        }
        let scrollable = self.rows - count;
        if scrollable == 0 {
            return 0..height;
        }
        let length = ((count * height + self.rows / 2) / self.rows).max(1);
        let start = (visible.start * (height - length) + scrollable / 2) / scrollable;
        start..start + length
    }
}

/// Both positions index aligned diff rows, not either file's line numbers.
#[derive(Clone, Copy, Debug)]
pub struct DiffViewport {
    pub top: usize,
    pub cursor: usize,
    follow_cursor: bool,
}

impl DiffViewport {
    const SCROLLOFF: usize = 10;

    pub fn new(cursor: usize) -> Self {
        Self {
            top: cursor.saturating_sub(Self::SCROLLOFF),
            cursor,
            follow_cursor: true,
        }
    }

    pub fn move_to(&mut self, line: usize) {
        self.cursor = line;
        self.follow_cursor = true;
    }

    /// A mouse click or a search result pinned to the top must not shift under the user.
    pub fn place_at(&mut self, line: usize) {
        self.cursor = line;
        self.follow_cursor = false;
    }

    pub fn scroll_by(&mut self, delta: isize, len: usize) {
        let last = len.saturating_sub(1);
        self.top = self.top.saturating_add_signed(delta).min(last);
        self.place_at(self.cursor.saturating_add_signed(delta).min(last));
    }

    /// Keep the cursor inside the scroll margins. A wrapped row and its inline notes
    /// use screen space, but neither introduces another cursor stop.
    pub fn fit(&mut self, len: usize, height: usize, row_height: impl Fn(usize) -> usize) {
        self.cursor = self.cursor.min(len.saturating_sub(1));
        let height = height.max(1);
        let margin = if self.follow_cursor {
            Self::SCROLLOFF.min((height - 1) / 2)
        } else {
            0
        };
        let mut top = self.cursor;
        let mut above = 0;
        while top > 0 && (top > self.top || above < margin) {
            let rows = row_height(top - 1);
            if above + rows >= height - margin {
                break;
            }
            above += rows;
            top -= 1;
        }

        // Near EOF, use the space below the last row for more context above.
        if len - top < height {
            let mut used = above + (self.cursor..len).map(&row_height).sum::<usize>();
            while used < height && top > 0 {
                let rows = row_height(top - 1);
                if used + rows > height {
                    break;
                }
                used += rows;
                top -= 1;
            }
        }
        self.top = top;
    }
}

pub struct AppState {
    pub file_diffs: Vec<FileDiff>,
    pub comparison: DiffComparison,
    pub sidebar_items: Vec<SidebarItem>,
    pub sidebar_visible: Vec<usize>,
    pub collapsed_dirs: HashSet<String>,
    pub current_file: usize,
    pub sidebar_selected: usize,
    pub sidebar_scroll: usize,
    pub sidebar_h_scroll: u16,
    pub viewport: DiffViewport,
    pub h_scroll: u16,
    pub focused_panel: FocusedPanel,
    pub show_sidebar: bool,
    pub settings: DiffViewSettings,
    pub diff_fullscreen: DiffFullscreen,
    pub search_state: SearchState,
    pub pending_key: PendingKey,
    pub needs_reload: bool,
    pub watching: bool,
    pub focused_hunk: Option<usize>,
    // Annotation fields
    pub annotations: Vec<Annotation>,
    annotation_next_id: u64,
    // Stacked mode fields
    pub stacked_mode: bool,
    pub stacked_commits: Vec<StackedCommitInfo>,
    pub current_commit_index: usize,
    /// VCS backend name ("git" or "jj")
    pub vcs_name: &'static str,
    // Selection state
    /// Which panel has selection focus
    pub diff_panel_focus: DiffPanelFocus,
    /// Current text selection
    pub selection: Selection,
    /// Whether a mouse drag is in progress
    pub is_dragging: bool,
    /// Whether to show the selection action tooltip
    pub show_selection_tooltip: bool,
    // Cached diff computation
    /// Cached side_by_side diff for current file (invalidated on file change)
    cached_side_by_side: Option<(usize, Vec<DiffLine>)>,
    pub overview: DiffOverview,
    /// Cached hunk starts for current file
    cached_hunks: Option<(usize, Vec<usize>)>,
    /// Cached total line count for current file (avoids recomputing diff for max_scroll)
    cached_total_lines: Option<(usize, usize)>,
    /// Cached syntax highlighters for current file (avoids re-parsing with tree-sitter every frame)
    cached_highlighters: Option<(usize, FileHighlighter, FileHighlighter)>,
    /// Cached parsed syntax tree
    pub cached_trees: TreeCache,
    /// Whether search matches need to be recomputed
    search_dirty: bool,
    /// Number of sticky context rows at the top of the rendered diff.
    /// Set by render_diff each frame, used by mouse handlers for coordinate mapping.
    pub content_row_offset: usize,
    /// Wrapped continuations and annotation gaps within the content area. Each entry is
    /// `(content_line_after, gap_height)` where `content_line_after` is the 0-based
    /// visible content line index after which an overlay gap of `gap_height` rows appears.
    /// Used by mouse handlers to correctly map screen rows to side_by_side indices.
    pub annotation_overlay_gaps: Vec<(usize, usize)>,
    /// Screen rectangles of currently-rendered annotation overlays.
    /// Set by render_diff each frame; used by mouse handlers to open the inline
    /// editor when the user clicks an existing annotation.
    pub annotation_rects: Vec<(u64, ratatui::layout::Rect)>,
    /// Screen rectangle of the active inline annotation editor, when present.
    /// Set by render_diff each frame; used by mouse handlers to detect clicks
    /// outside the editor (save if non-empty, cancel if empty).
    pub editor_rect: Option<ratatui::layout::Rect>,
    /// Total added lines across all files in the current diff. Recomputed on reload.
    pub total_added: usize,
    /// Total removed lines across all files in the current diff. Recomputed on reload.
    pub total_removed: usize,
}

fn compute_total_line_stats(file_diffs: &[FileDiff]) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for diff in file_diffs {
        if diff.is_binary {
            continue;
        }
        let (a, r) = count_added_removed(&diff.old_content, &diff.new_content);
        added += a;
        removed += r;
    }
    (added, removed)
}

impl AppState {
    pub fn new(
        (file_diffs, comparison): (Vec<FileDiff>, DiffComparison),
        focus_file: Option<&str>,
    ) -> Self {
        let sidebar_items = build_file_tree(&file_diffs);
        let collapsed_dirs = HashSet::new();
        let sidebar_visible = build_sidebar_visible_indices(&sidebar_items, &collapsed_dirs);
        let (sidebar_selected, current_file) = if let Some(focus_path) = focus_file {
            if let Some(file_idx) = file_diffs.iter().position(|f| f.filename == focus_path) {
                let sidebar_idx = sidebar_visible
                    .iter()
                    .position(|&idx| {
                        matches!(sidebar_items[idx], SidebarItem::File { file_index, .. } if file_index == file_idx)
                    })
                    .unwrap_or(0);
                (sidebar_idx, file_idx)
            } else {
                eprintln!(
                    "\x1b[93mwarning:\x1b[0m --focus file '{}' not found in diff, using first file",
                    focus_path
                );
                Self::find_first_file(&sidebar_items, &sidebar_visible)
            }
        } else {
            Self::find_first_file(&sidebar_items, &sidebar_visible)
        };
        let settings = DiffViewSettings::default();
        let (total_added, total_removed) = compute_total_line_stats(&file_diffs);
        let (cursor, focused_hunk) = if !file_diffs.is_empty() && current_file < file_diffs.len() {
            let diff = &file_diffs[current_file];
            let side_by_side =
                compute_side_by_side(&diff.old_content, &diff.new_content, settings.tab_width);
            let hunks = find_hunk_starts(&side_by_side);
            let focused = if hunks.is_empty() { None } else { Some(0) };
            (hunks.first().copied().unwrap_or(0), focused)
        } else {
            (0, None)
        };

        Self {
            file_diffs,
            comparison,
            sidebar_items,
            sidebar_visible,
            collapsed_dirs,
            current_file,
            sidebar_selected,
            sidebar_scroll: 0,
            sidebar_h_scroll: 0,
            viewport: DiffViewport::new(cursor),
            h_scroll: 0,
            focused_panel: FocusedPanel::default(),
            show_sidebar: true,
            settings,
            diff_fullscreen: DiffFullscreen::default(),
            search_state: SearchState::default(),
            pending_key: PendingKey::default(),
            needs_reload: false,
            watching: false,
            focused_hunk,
            annotations: Vec::new(),
            annotation_next_id: 0,
            stacked_mode: false,
            stacked_commits: Vec::new(),
            current_commit_index: 0,
            vcs_name: "git", // Default, will be set by caller
            diff_panel_focus: DiffPanelFocus::default(),
            selection: Selection::default(),
            is_dragging: false,
            show_selection_tooltip: false,
            cached_side_by_side: None,
            overview: DiffOverview::default(),
            cached_hunks: None,
            cached_total_lines: None,
            cached_highlighters: None,
            cached_trees: TreeCache::default(),
            search_dirty: true,
            content_row_offset: 0,
            annotation_overlay_gaps: Vec::new(),
            annotation_rects: Vec::new(),
            editor_rect: None,
            total_added,
            total_removed,
        }
    }

    fn find_first_file(sidebar_items: &[SidebarItem], sidebar_visible: &[usize]) -> (usize, usize) {
        for (visible_idx, &item_idx) in sidebar_visible.iter().enumerate() {
            if let SidebarItem::File { file_index, .. } = &sidebar_items[item_idx] {
                return (visible_idx, *file_index);
            }
        }
        (0, 0)
    }

    /// Get cached side_by_side diff for current file, computing if necessary
    pub fn get_side_by_side(&mut self) -> &[DiffLine] {
        if self.file_diffs.is_empty() {
            return &[];
        }

        let current = self.current_file;
        let needs_recompute = match &self.cached_side_by_side {
            Some((cached_file, _)) => *cached_file != current,
            None => true,
        };

        if needs_recompute {
            let diff = &self.file_diffs[current];
            let side_by_side = compute_side_by_side(
                &diff.old_content,
                &diff.new_content,
                self.settings.tab_width,
            );
            let hunks = find_hunk_starts(&side_by_side);
            let total = side_by_side.len();
            self.cached_side_by_side = Some((current, side_by_side));
            self.cached_hunks = Some((current, hunks));
            self.cached_total_lines = Some((current, total));
            let filename = self.file_diffs[current].filename.clone();
            let old_source = &self.file_diffs[current].old_content;
            let new_source = &self.file_diffs[current].new_content;
            let Some(lang_ctx) = get_language_context(&filename) else {
                return &self.cached_side_by_side.as_ref().unwrap().1;
            };
            let mut parser = Parser::new();
            if parser.set_language(&lang_ctx.language).is_ok() {
                let old_tree = self.cached_trees.old_file_trees.get(&filename);
                if let Some(tree) = parser.parse(old_source, old_tree) {
                    self.cached_trees
                        .old_file_trees
                        .insert(filename.clone(), tree);
                }
                let new_tree = self.cached_trees.new_file_trees.get(&filename);
                if let Some(tree) = parser.parse(new_source, new_tree) {
                    self.cached_trees.new_file_trees.insert(filename, tree);
                }
            }
        }

        &self.cached_side_by_side.as_ref().unwrap().1
    }

    /// Get cached hunk starts for current file
    pub fn get_hunks(&mut self) -> &[usize] {
        // Ensure side_by_side is computed (which also computes hunks)
        let _ = self.get_side_by_side();
        &self.cached_hunks.as_ref().unwrap().1
    }

    /// Ensure the side_by_side and hunk caches are populated for the current file.
    /// Call this before using `side_by_side_ref()` or `hunks_ref()`.
    pub fn ensure_cache(&mut self) {
        if self.file_diffs.is_empty() {
            return;
        }
        let current = self.current_file;
        let needs_recompute = match &self.cached_side_by_side {
            Some((cached_file, _)) => *cached_file != current,
            None => true,
        };
        if needs_recompute {
            let diff = &self.file_diffs[current];
            let sbs = compute_side_by_side(
                &diff.old_content,
                &diff.new_content,
                self.settings.tab_width,
            );
            let hnks = find_hunk_starts(&sbs);
            let total = sbs.len();
            self.cached_side_by_side = Some((current, sbs));
            self.cached_hunks = Some((current, hnks));
            self.cached_total_lines = Some((current, total));
            let filename = self.file_diffs[current].filename.clone();
            let old_source = &self.file_diffs[current].old_content;
            let new_source = &self.file_diffs[current].new_content;
            let Some(lang_ctx) = get_language_context(&filename) else {
                return;
            };
            let mut parser = Parser::new();
            if parser.set_language(&lang_ctx.language).is_ok() {
                let old_tree = self.cached_trees.old_file_trees.get(&filename);
                if let Some(tree) = parser.parse(old_source, old_tree) {
                    self.cached_trees
                        .old_file_trees
                        .insert(filename.clone(), tree);
                }
                let new_tree = self.cached_trees.new_file_trees.get(&filename);
                if let Some(tree) = parser.parse(new_source, new_tree) {
                    self.cached_trees.new_file_trees.insert(filename, tree);
                }
            }
        }
    }

    /// Get an immutable reference to the cached side_by_side data.
    /// Must call `ensure_cache()` first.
    pub fn side_by_side_ref(&self) -> &[DiffLine] {
        match &self.cached_side_by_side {
            Some((_, ref data)) => data,
            None => &[],
        }
    }

    /// Get an immutable reference to the cached hunk starts.
    /// Must call `ensure_cache()` first.
    pub fn hunks_ref(&self) -> &[usize] {
        match &self.cached_hunks {
            Some((_, ref data)) => data,
            None => &[],
        }
    }

    /// Ensure cache is populated and update search matches.
    /// Combines the mutable cache population with search update to avoid borrow conflicts.
    pub fn update_search_matches(&mut self) {
        self.ensure_cache();
        if self.search_dirty {
            let sbs = match &self.cached_side_by_side {
                Some((_, data)) => data.as_slice(),
                None => &[],
            };
            self.search_state.update_matches(sbs, self.diff_fullscreen);
            self.search_dirty = false;
        }
    }

    /// Mark search matches as needing recomputation
    pub fn mark_search_dirty(&mut self) {
        self.search_dirty = true;
    }

    /// Get the cached total line count for the current file.
    /// Ensures cache is populated first.
    pub fn total_lines(&mut self) -> usize {
        self.ensure_cache();
        self.cached_total_lines
            .as_ref()
            .map(|(_, n)| *n)
            .unwrap_or(0)
    }

    /// Get cached FileHighlighters for the current file, creating them if needed.
    /// Returns (old_highlighter, new_highlighter).
    pub fn get_highlighters(&mut self) -> (&FileHighlighter, &FileHighlighter) {
        let current = self.current_file;
        let needs_recompute = match &self.cached_highlighters {
            Some((cached_file, _, _)) => *cached_file != current,
            None => true,
        };
        if needs_recompute {
            let diff = &self.file_diffs[current];
            let old_hl = FileHighlighter::new(&diff.old_content, &diff.filename);
            let new_hl = FileHighlighter::new(&diff.new_content, &diff.filename);
            self.cached_highlighters = Some((current, old_hl, new_hl));
        }
        let (_, old_hl, new_hl) = self.cached_highlighters.as_ref().unwrap();
        (old_hl, new_hl)
    }

    /// Get cached highlighters without triggering recompute.
    /// Must call get_highlighters() at least once first for current file.
    pub fn highlighters_ref(&self) -> Option<(&FileHighlighter, &FileHighlighter)> {
        self.cached_highlighters
            .as_ref()
            .map(|(_, old_hl, new_hl)| (old_hl, new_hl))
    }

    /// Invalidate the cache (call when file changes)
    pub fn invalidate_cache(&mut self) {
        self.cached_side_by_side = None;
        self.overview = DiffOverview::default();
        self.cached_hunks = None;
        self.cached_total_lines = None;
        self.cached_highlighters = None;
        self.search_dirty = true;
        self.content_row_offset = 0;
        self.annotation_overlay_gaps.clear();
        self.annotation_rects.clear();
        self.editor_rect = None;
    }

    /// Adjust a screen-relative content row for annotation overlay gaps.
    /// Returns `Some(adjusted_content_y)` for content rows, or `None` if the
    /// click landed inside an annotation overlay.
    pub fn adjust_for_overlay_gaps(&self, content_y: usize) -> Option<usize> {
        let mut cumulative = 0;
        for &(after_line, gap_height) in &self.annotation_overlay_gaps {
            let gap_screen_start = after_line + 1 + cumulative;
            let gap_screen_end = gap_screen_start + gap_height;
            if content_y < gap_screen_start {
                break; // Before this gap
            }
            if content_y < gap_screen_end {
                return None; // Inside an overlay gap
            }
            cumulative += gap_height;
        }
        Some(content_y - cumulative)
    }

    /// Like `adjust_for_overlay_gaps`, but if the position is inside a gap,
    /// returns the content line just before the gap instead of None.
    /// Used for drag operations where we always need a valid line.
    pub fn adjust_for_overlay_gaps_clamped(&self, content_y: usize) -> usize {
        let mut cumulative = 0;
        for &(after_line, gap_height) in &self.annotation_overlay_gaps {
            let gap_screen_start = after_line + 1 + cumulative;
            let gap_screen_end = gap_screen_start + gap_height;
            if content_y < gap_screen_start {
                break;
            }
            if content_y < gap_screen_end {
                return after_line; // Map to the content line just before the gap
            }
            cumulative += gap_height;
        }
        content_y - cumulative
    }

    /// Clear all selection state
    pub fn clear_selection(&mut self) {
        self.diff_panel_focus = DiffPanelFocus::None;
        self.selection = Selection::default();
        self.is_dragging = false;
        self.show_selection_tooltip = false;
    }

    /// Start a new selection
    pub fn start_selection(&mut self, panel: DiffPanelFocus, pos: CursorPosition, mode: SelectionMode) {
        self.diff_panel_focus = panel;
        self.selection = Selection {
            panel,
            anchor: pos,
            head: pos,
            mode,
        };
        self.is_dragging = true;
    }

    /// Extend the current selection to a new position
    pub fn extend_selection(&mut self, pos: CursorPosition) {
        if self.is_dragging {
            self.selection.head = pos;
        }
    }

    /// End the drag operation but keep the selection
    pub fn end_drag(&mut self) {
        self.is_dragging = false;
        // Show tooltip only if there's an actual selection (not just a click)
        if self.selection.is_active() && self.selection.anchor != self.selection.head {
            self.show_selection_tooltip = true;
        }
    }

    /// Set the VCS backend name
    pub fn set_vcs_name(&mut self, name: &'static str) {
        self.vcs_name = name;
    }

    pub fn sidebar_visible_len(&self) -> usize {
        self.sidebar_visible.len()
    }

    pub fn sidebar_item_at_visible(&self, visible_index: usize) -> Option<&SidebarItem> {
        self.sidebar_visible
            .get(visible_index)
            .and_then(|idx| self.sidebar_items.get(*idx))
    }

    pub fn sidebar_visible_index_for_file(&self, file_index: usize) -> Option<usize> {
        self.sidebar_visible.iter().position(|idx| {
            matches!(self.sidebar_items[*idx], SidebarItem::File { file_index: fi, .. } if fi == file_index)
        })
    }

    pub fn sidebar_visible_index_for_dir(&self, dir_path: &str) -> Option<usize> {
        self.sidebar_visible.iter().position(|idx| {
            matches!(&self.sidebar_items[*idx], SidebarItem::Directory { path, .. } if path == dir_path)
        })
    }

    pub fn rebuild_sidebar_visible(&mut self) {
        let existing_dirs: HashSet<String> = self
            .sidebar_items
            .iter()
            .filter_map(|item| match item {
                SidebarItem::Directory { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        self.collapsed_dirs
            .retain(|path| existing_dirs.contains(path));
        self.sidebar_visible =
            build_sidebar_visible_indices(&self.sidebar_items, &self.collapsed_dirs);

        if self.sidebar_visible.is_empty() {
            self.sidebar_selected = 0;
            self.sidebar_scroll = 0;
            return;
        }

        if let Some(idx) = self.sidebar_visible_index_for_file(self.current_file) {
            self.sidebar_selected = idx;
        } else if self.sidebar_selected >= self.sidebar_visible.len() {
            self.sidebar_selected = self.sidebar_visible.len() - 1;
        }

        if self.sidebar_scroll >= self.sidebar_visible.len() {
            self.sidebar_scroll = self.sidebar_visible.len() - 1;
        }
    }

    pub fn toggle_directory(&mut self, dir_path: &str) {
        let selected_item = self.sidebar_item_at_visible(self.sidebar_selected).cloned();
        let collapsing = !self.collapsed_dirs.contains(dir_path);

        if collapsing {
            self.collapsed_dirs.insert(dir_path.to_string());
        } else {
            self.collapsed_dirs.remove(dir_path);
        }

        self.rebuild_sidebar_visible();

        if collapsing {
            if let Some(item) = &selected_item {
                let path = sidebar_item_path(item);
                if is_child_path(path, dir_path) {
                    if let Some(idx) = self.sidebar_visible_index_for_dir(dir_path) {
                        self.sidebar_selected = idx;
                        return;
                    }
                }
            }
        }

        if let Some(item) = selected_item {
            match item {
                SidebarItem::Directory { path, .. } => {
                    if let Some(idx) = self.sidebar_visible_index_for_dir(&path) {
                        self.sidebar_selected = idx;
                    }
                }
                SidebarItem::File { file_index, .. } => {
                    if let Some(idx) = self.sidebar_visible_index_for_file(file_index) {
                        self.sidebar_selected = idx;
                    }
                }
            }
        }
    }

    pub fn reveal_file(&mut self, file_index: usize) {
        if file_index >= self.file_diffs.len() {
            return;
        }
        let path = self.file_diffs[file_index].filename.clone();
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() > 1 {
            for i in 0..parts.len() - 1 {
                let dir_path = parts[..=i].join("/");
                self.collapsed_dirs.remove(&dir_path);
            }
        }
        self.rebuild_sidebar_visible();
        if let Some(idx) = self.sidebar_visible_index_for_file(file_index) {
            self.sidebar_selected = idx;
        }
    }

    /// Initialize stacked mode with commits
    pub fn init_stacked_mode(&mut self, commits: Vec<StackedCommitInfo>) {
        self.stacked_mode = true;
        self.stacked_commits = commits;
        self.current_commit_index = 0;
    }

    /// Get the current commit info if in stacked mode
    pub fn current_commit(&self) -> Option<&StackedCommitInfo> {
        if self.stacked_mode {
            self.stacked_commits.get(self.current_commit_index)
        } else {
            None
        }
    }

    /// Reload file diffs, preserving scroll position and current file when possible.
    pub fn reload(&mut self, (file_diffs, comparison): (Vec<FileDiff>, DiffComparison)) {
        // Store current state to preserve
        let old_filename = self
            .file_diffs
            .get(self.current_file)
            .map(|f| f.filename.clone());

        self.file_diffs = file_diffs;
        self.comparison = comparison;
        let (total_added, total_removed) = compute_total_line_stats(&self.file_diffs);
        self.total_added = total_added;
        self.total_removed = total_removed;
        self.sidebar_items = build_file_tree(&self.file_diffs);

        // Preserve current file selection
        let preserved = old_filename
            .as_ref()
            .and_then(|name| self.file_diffs.iter().position(|f| f.filename == *name));
        self.current_file = preserved.unwrap_or(0);

        self.rebuild_sidebar_visible();

        self.needs_reload = false;
        self.invalidate_cache(); // Clear cache after reload

        if preserved.is_some() {
            let last = self.total_lines().saturating_sub(1);
            self.viewport.cursor = self.viewport.cursor.min(last);
            self.viewport.top = self.viewport.top.min(self.viewport.cursor);
            self.focused_hunk = self
                .hunks_ref()
                .len()
                .checked_sub(1)
                .map(|last| self.focused_hunk.unwrap_or(0).min(last));
            self.focus_hunk_at_cursor();
        } else if self.file_diffs.is_empty() {
            self.viewport = DiffViewport::new(0);
            self.focused_hunk = None;
        } else {
            self.select_file(self.current_file);
        }
    }

    pub fn select_file(&mut self, file_index: usize) {
        self.current_file = file_index;
        self.diff_fullscreen = DiffFullscreen::None;
        self.clear_selection(); // Clear selection when changing files
        self.invalidate_cache(); // Clear cache for new file

        // Use cached computation
        let first = self.get_hunks().first().copied();
        self.viewport = DiffViewport::new(first.unwrap_or(0));
        self.h_scroll = 0;
        self.focused_hunk = first.map(|_| 0);
    }

    pub fn move_cursor(&mut self, delta: isize) {
        let last = self.total_lines().saturating_sub(1);
        self.move_cursor_to(self.viewport.cursor.saturating_add_signed(delta).min(last));
    }

    pub fn move_cursor_to(&mut self, line: usize) {
        self.viewport.move_to(line);
        self.focus_hunk_at_cursor();
    }

    pub fn place_cursor_at(&mut self, line: usize) {
        self.viewport.place_at(line);
        self.focus_hunk_at_cursor();
    }

    pub fn scroll_by(&mut self, delta: isize) {
        let len = self.total_lines();
        self.viewport.scroll_by(delta, len);
        self.focus_hunk_at_cursor();
    }

    /// Context lines keep the last review target. Never snap to the hunk start.
    fn focus_hunk_at_cursor(&mut self) {
        let cursor = self.viewport.cursor;
        if self
            .get_side_by_side()
            .get(cursor)
            .is_some_and(|row| row.change_type != ChangeType::Equal)
        {
            self.focused_hunk = self
                .hunks_ref()
                .partition_point(|&start| start <= cursor)
                .checked_sub(1);
        }
    }

    pub fn move_hunk(&mut self, forward: bool) {
        self.ensure_cache();
        let hunks = self.hunks_ref();
        if hunks.is_empty() {
            return;
        }
        let index = match (self.focused_hunk, forward) {
            (Some(i), true) => (i + 1).min(hunks.len() - 1),
            (Some(i), false) => i.saturating_sub(1),
            (None, true) => hunks
                .iter()
                .position(|&h| h > self.viewport.cursor)
                .unwrap_or(0),
            (None, false) => hunks
                .iter()
                .rposition(|&h| h < self.viewport.cursor)
                .unwrap_or(hunks.len() - 1),
        };
        self.viewport.move_to(hunks[index]);
        self.focused_hunk = Some(index);
        self.clear_selection();
    }

    /// Get annotation by id
    pub fn get_annotation_by_id(&self, id: u64) -> Option<&Annotation> {
        self.annotations.iter().find(|a| a.id == id)
    }

    pub fn annotations_for_file<'a>(
        &'a self,
        filename: &'a str,
    ) -> impl Iterator<Item = &'a Annotation> {
        self.annotations
            .iter()
            .filter(move |a| a.filename == filename && a.comparison == self.comparison)
    }

    /// Only the focused hunk is reviewed, even when the cursor is on a context line.
    pub fn annotation_target(&mut self) -> Option<AnnotationTarget> {
        let index = self.focused_hunk?;
        if self.file_diffs.get(self.current_file)?.is_binary {
            return None;
        }
        self.ensure_cache();
        let start = *self.hunks_ref().get(index)?;
        let lines = self.side_by_side_ref();
        let row = lines.get(self.viewport.cursor)?;
        let cursor = row
            .line_number(DiffPanelFocus::New)
            .map(CursorLine::New)
            .or_else(|| row.line_number(DiffPanelFocus::Old).map(CursorLine::Old))?;
        let rows = &lines[start..];
        let end = rows
            .iter()
            .position(|row| matches!(row.change_type, ChangeType::Equal))
            .unwrap_or(rows.len());
        let hunk = &rows[..end];
        AnnotationTarget::line_range(DiffPanelFocus::New, hunk, cursor)
            .or_else(|| AnnotationTarget::line_range(DiffPanelFocus::Old, hunk, cursor))
    }

    /// Add a new annotation, returns its id
    pub fn add_annotation(
        &mut self,
        filename: String,
        target: AnnotationTarget,
        content: String,
        created_at: SystemTime,
    ) -> u64 {
        let id = self.annotation_next_id;
        self.annotation_next_id += 1;
        self.annotations.push(Annotation {
            id,
            filename,
            comparison: self.comparison.clone(),
            target,
            content,
            created_at,
        });
        id
    }

    /// Update an existing annotation's content
    pub fn update_annotation(&mut self, id: u64, content: String) {
        if let Some(ann) = self.annotations.iter_mut().find(|a| a.id == id) {
            ann.content = content;
        }
    }

    /// Remove an annotation by id
    pub fn remove_annotation(&mut self, id: u64) {
        self.annotations.retain(|a| a.id != id);
    }

    pub fn format_annotations_for_export(&self) -> String {
        format_review(self.annotations.iter().map(|ann| {
            (
                &ann.comparison,
                ann.filename.as_str(),
                ann.target,
                ann.content.as_str(),
            )
        }))
    }

    pub fn format_draft(&self, filename: &str, target: AnnotationTarget, content: &str) -> String {
        format_review([(&self.comparison, filename, target, content)])
    }
}

/// Saved comments and unsaved drafts share the same revision and line-range format.
fn format_review<'a>(
    comments: impl IntoIterator<Item = (&'a DiffComparison, &'a str, AnnotationTarget, &'a str)>,
) -> String {
    let mut result = String::new();
    let mut previous = None;
    for (comparison, filename, target, content) in comments {
        if !result.is_empty() {
            result.push_str("\n\n");
        }
        if previous != Some(comparison) {
            write!(
                result,
                "Compare: {} -> {}\n\n",
                comparison.base, comparison.target
            )
            .unwrap();
            previous = Some(comparison);
        }
        write!(result, "{filename}:{}", target.start_line).unwrap();
        if target.start_line != target.end_line {
            write!(result, "-{}", target.end_line).unwrap();
        }
        let revision = match target.panel {
            DiffPanelFocus::Old => &comparison.base,
            _ => &comparison.target,
        };
        writeln!(result, " ({revision})\nCursor: {}", target.cursor).unwrap();
        result.push_str(content);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::diff::types::FileStatus;

    fn working_tree(files: Vec<FileDiff>) -> (Vec<FileDiff>, DiffComparison) {
        (
            files,
            DiffComparison {
                base: "1511c0a".into(),
                target: "working tree".into(),
            },
        )
    }

    fn make_file_diff(filename: &str) -> FileDiff {
        FileDiff {
            filename: filename.to_string(),
            old_content: String::new(),
            new_content: "content\n".to_string(),
            status: FileStatus::Added,
            is_binary: false,
        }
    }

    #[test]
    fn overview_rescales_changes_without_losing_single_lines() {
        use ChangeType::{Delete, Equal, Insert, Modified};

        let rows = compute_side_by_side("old\nsame\n", "same\nnew\n", 4);
        let mut overview = DiffOverview::default();
        overview.update(&rows, 1);
        assert_eq!(overview.marks, [Modified]);
        assert_eq!(overview.project(2..3), 0..1);
        overview.update(&rows, 6);
        assert_eq!(overview.marks, [Delete, Delete, Equal, Equal, Insert, Insert]);
        assert_eq!(overview.project(1..3), 2..6);
        assert_eq!((overview.added, overview.removed), (1, 1));
        overview.update(&rows, 0);
        assert!(overview.project(0..3).is_empty());
        overview.update(&[], 6);
        assert!(overview.project(0..6).is_empty());
    }

    #[test]
    fn overview_scope_keeps_its_length_while_scrolling() {
        let overview = DiffOverview {
            rows: 800,
            marks: vec![ChangeType::Equal; 40],
            ..Default::default()
        };
        for top in 0..=760 {
            let start = (top + 10) / 20;
            assert_eq!(overview.scope(top..top + 40), start..start + 2);
        }
        assert_eq!(overview.scope(799..800), 39..40);
        assert_eq!(overview.scope(0..800), 0..40);
        assert!(overview.scope(0..0).is_empty());
    }

    #[test]
    fn overview_resets_on_file_change_and_same_length_reload() {
        let deleted = FileDiff {
            old_content: "content\n".into(),
            new_content: String::new(),
            status: FileStatus::Deleted,
            ..make_file_diff("b.txt")
        };
        let mut state = AppState::new(working_tree(vec![make_file_diff("a.txt"), deleted]), None);
        let check = |state: &mut AppState, mark| {
            state.ensure_cache();
            let rows = &state.cached_side_by_side.as_ref().unwrap().1;
            state.overview.update(rows, 8);
            assert_eq!(state.overview.marks, [mark; 8]);
        };
        check(&mut state, ChangeType::Insert);
        state.select_file(1);
        check(&mut state, ChangeType::Delete);
        state.reload(working_tree(vec![make_file_diff("a.txt"), make_file_diff("b.txt")]));
        check(&mut state, ChangeType::Insert);
    }

    #[test]
    fn test_focus_selects_matching_file() {
        let diffs = vec![
            make_file_diff("src/main.rs"),
            make_file_diff("src/lib.rs"),
            make_file_diff("README.md"),
        ];

        let state = AppState::new(working_tree(diffs), Some("src/lib.rs"));

        assert_eq!(state.file_diffs[state.current_file].filename, "src/lib.rs");
    }

    #[test]
    fn test_focus_none_selects_first_file_in_sidebar() {
        let diffs = vec![make_file_diff("bbb.rs"), make_file_diff("aaa.rs")];

        let state = AppState::new(working_tree(diffs), None);

        // Sidebar sorts alphabetically, so aaa.rs (index 1) appears first
        assert_eq!(state.file_diffs[state.current_file].filename, "aaa.rs");
    }

    #[test]
    fn test_focus_not_found_falls_back_to_first_in_sidebar() {
        let diffs = vec![make_file_diff("bbb.rs"), make_file_diff("aaa.rs")];

        let state = AppState::new(working_tree(diffs), Some("nonexistent.rs"));

        // Falls back to first file in sorted sidebar order
        assert_eq!(state.file_diffs[state.current_file].filename, "aaa.rs");
    }

    #[test]
    fn test_focus_updates_sidebar_selection() {
        let diffs = vec![
            make_file_diff("aaa.rs"),
            make_file_diff("bbb.rs"),
            make_file_diff("ccc.rs"),
        ];

        let state = AppState::new(working_tree(diffs), Some("ccc.rs"));

        if let Some(SidebarItem::File { file_index, .. }) = state.sidebar_item_at_visible(state.sidebar_selected) {
            assert_eq!(*file_index, state.current_file);
        } else {
            panic!("sidebar_selected should point to a file");
        }
    }

    #[test]
    fn test_focus_empty_diffs() {
        let diffs = vec![];

        let state = AppState::new(working_tree(diffs), Some("any.rs"));

        assert_eq!(state.current_file, 0);
        assert!(state.file_diffs.is_empty());
    }

    #[test]
    fn export_uses_only_locations_and_verbatim_comments() {
        let mut state = AppState::new(working_tree(vec![]), None);
        assert!(state.format_annotations_for_export().is_empty());
        let now = SystemTime::UNIX_EPOCH;
        state.add_annotation(
            "README.md".into(),
            AnnotationTarget {
                panel: DiffPanelFocus::New,
                start_line: 21,
                end_line: 23,
                cursor: CursorLine::New(22),
            },
            "评论1\n第二行".into(),
            now,
        );
        state.add_annotation(
            "release.sh".into(),
            AnnotationTarget {
                panel: DiffPanelFocus::Old,
                start_line: 5,
                end_line: 5,
                cursor: CursorLine::Old(5),
            },
            "trailing space ".into(),
            now,
        );
        assert_eq!(
            state.format_annotations_for_export(),
            "Compare: 1511c0a -> working tree\n\nREADME.md:21-23 (working tree)\nCursor: new L22\n评论1\n第二行\n\nrelease.sh:5 (1511c0a)\nCursor: old L5\ntrailing space "
        );
    }

    #[test]
    fn draft_uses_the_current_comparison_without_changing_saved_notes() {
        let mut state = AppState::new(working_tree(vec![make_file_diff("review.txt")]), None);
        let target = state.annotation_target().unwrap();
        state.add_annotation(
            "review.txt".into(),
            target,
            "saved".into(),
            SystemTime::UNIX_EPOCH,
        );
        let saved = state.format_annotations_for_export();
        let deleted = AnnotationTarget {
            panel: DiffPanelFocus::Old,
            start_line: 4,
            end_line: 6,
            cursor: CursorLine::New(7),
        };
        assert_eq!(
            state.format_draft("other.txt", deleted, "只发这条\n第二行"),
            "Compare: 1511c0a -> working tree\n\nother.txt:4-6 (1511c0a)\nCursor: new L7\n只发这条\n第二行"
        );
        assert_eq!(state.format_annotations_for_export(), saved);
    }

    #[test]
    fn cursor_scrolloff_moves_only_at_the_margins_and_clamps_at_eof() {
        let mut view = DiffViewport::new(0);
        for (line, top) in [
            (0, 0),
            (29, 0),
            (30, 1),
            (60, 31),
            (41, 31),
            (40, 30),
            (99, 60),
            (0, 0),
        ] {
            view.move_to(line);
            view.fit(100, 40, |_| 1);
            assert_eq!(view.top, top, "cursor at {line}");
        }
        view.move_to(52);
        view.fit(100, 9, |_| 1);
        assert_eq!(view.top, 48);
        view.fit(3, 9, |_| 1);
        assert_eq!((view.cursor, view.top), (2, 0));
        view.fit(0, 0, |_| 1);
        assert_eq!((view.cursor, view.top), (0, 0));
    }

    #[test]
    fn cursor_scrolloff_counts_screen_rows_not_cursor_stops() {
        let mut view = DiffViewport::new(0);
        let height = |line| if line == 10 { 5 } else { 1 };
        view.move_to(25);
        view.fit(100, 40, height);
        assert_eq!(view.top, 0);
        view.move_to(26);
        view.fit(100, 40, height);
        assert_eq!(view.top, 1);
        view.move_to(11);
        view.fit(100, 5, height);
        assert_eq!((view.cursor, view.top), (11, 11));
    }

    #[test]
    fn hunk_range_never_mixes_old_and_new_line_numbers() {
        let file = FileDiff {
            filename: "review.txt".into(),
            old_content: "header\ngone1\ngone2\nkeep\nold1\nold2\nold3\n".into(),
            new_content: "header\nkeep\nnew\n".into(),
            status: FileStatus::Modified,
            is_binary: false,
        };
        let mut state = AppState::new(working_tree(vec![file]), None);
        assert_eq!(state.viewport.cursor, 1);
        state.move_cursor(1);
        assert_eq!(state.viewport.cursor, 2);
        state.move_cursor(1);
        assert_eq!((state.viewport.cursor, state.focused_hunk), (3, Some(0)));
        assert!(matches!(
            state.annotation_target(),
            Some(AnnotationTarget {
                panel: DiffPanelFocus::Old,
                start_line: 2,
                end_line: 3,
                cursor: CursorLine::New(2),
            })
        ));
        // Land on the unpaired deletion inside the second hunk, not its start.
        state.move_cursor(2);
        assert_eq!((state.viewport.cursor, state.focused_hunk), (5, Some(1)));
        state.move_cursor(-1);
        assert_eq!(state.viewport.cursor, 4);
        assert!(matches!(
            state.annotation_target(),
            Some(AnnotationTarget {
                panel: DiffPanelFocus::New,
                start_line: 3,
                end_line: 3,
                cursor: CursorLine::New(3),
            })
        ));

        // Even a selection on the old side cannot change the review target.
        state.start_selection(
            DiffPanelFocus::Old,
            CursorPosition { line: 5, column: 0 },
            SelectionMode::Line,
        );
        assert!(matches!(
            state.annotation_target(),
            Some(AnnotationTarget {
                panel: DiffPanelFocus::New,
                start_line: 3,
                end_line: 3,
                cursor: CursorLine::New(3),
            })
        ));
        // The unpaired deletion belongs to the same new-side hunk.
        state.move_cursor(1);
        assert!(matches!(
            state.annotation_target(),
            Some(AnnotationTarget {
                panel: DiffPanelFocus::New,
                start_line: 3,
                end_line: 3,
                cursor: CursorLine::Old(6),
            })
        ));
        state.move_hunk(false);
        assert_eq!((state.viewport.cursor, state.focused_hunk), (1, Some(0)));
    }

    #[test]
    fn scrolling_and_placing_the_cursor_focus_only_the_landing_hunk() {
        let file = FileDiff {
            old_content: "one\nsame\ntwo\nthree\ntail\n".into(),
            new_content: "first\nsame\nsecond\nthird\ntail\n".into(),
            status: FileStatus::Modified,
            ..make_file_diff("review.txt")
        };
        let mut state = AppState::new(working_tree(vec![file]), None);
        state.scroll_by(3);
        assert_eq!((state.viewport.top, state.viewport.cursor), (3, 3));
        assert_eq!(state.focused_hunk, Some(1));
        state.place_cursor_at(1);
        assert_eq!(state.focused_hunk, Some(1));
        state.place_cursor_at(0);
        assert_eq!(state.focused_hunk, Some(0));
        state.move_cursor_to(4);
        assert_eq!(state.focused_hunk, Some(0));
        state.move_hunk(true);
        assert_eq!((state.viewport.cursor, state.focused_hunk), (2, Some(1)));
    }

    #[test]
    fn hunk_notes_keep_the_reviewed_revision_across_reload() {
        let deleted = FileDiff {
            filename: "gone.txt".into(),
            old_content: "removed\n".into(),
            new_content: String::new(),
            status: FileStatus::Deleted,
            is_binary: false,
        };
        let mut state = AppState::new(working_tree(vec![deleted]), None);
        let target = state.annotation_target().unwrap();
        let now = SystemTime::UNIX_EPOCH;
        state.add_annotation("gone.txt".into(), target, "why?".into(), now);
        state.focused_hunk = None;
        assert!(state.annotation_target().is_none());
        let other = DiffComparison {
            base: "abcdef0".into(),
            target: "1234567".into(),
        };
        state.reload((vec![make_file_diff("other.txt")], other));
        let target = state.annotation_target().unwrap();
        state.add_annotation("other.txt".into(), target, "ok".into(), now);
        assert_eq!(
            state.format_annotations_for_export(),
            "Compare: 1511c0a -> working tree\n\ngone.txt:1 (1511c0a)\nCursor: old L1\nwhy?\n\nCompare: abcdef0 -> 1234567\n\nother.txt:1 (1234567)\nCursor: new L1\nok"
        );
    }
}
