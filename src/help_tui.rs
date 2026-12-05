//! Interactive scrollable help browser (`tunr help-tui`).
//!
//! Dynamically introspects the live `clap::Command` tree (including nested subcommands
//! and active shared-library plugins) and pairs it with curated usage examples, TUI
//! keybindings, and environment variable documentation.

use std::collections::HashMap;
use std::time::Duration;

use clap::{Arg, ArgAction};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, HighlightSpacing, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState,
};
use tokio::time::MissedTickBehavior;

use crate::cli::build_clap_command;
use crate::error::Result;
use crate::platform::ShutdownSignals;
use crate::plugin::PluginCommandMeta;
use crate::theme::Theme;
use crate::tui_common::{
    TerminalSession, border_type, list_highlight_style, paint_background, truncate_to_width,
    use_ascii_glyphs,
};

const SIDEBAR_MIN_WIDTH: u16 = 88;
const SIDEBAR_WIDTH: u16 = 25;
const TUI_TICK_INTERVAL: Duration = Duration::from_millis(80);

/// Logical grouping for sections shown in `tunr help-tui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelpCategory {
    Overview,
    Playback,
    Library,
    Media,
    Config,
    Plugin,
    Environment,
}

impl HelpCategory {
    fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Playback => "Playback & Transport",
            Self::Library => "Library & Playlists",
            Self::Media => "Search, Preview & Download",
            Self::Config => "Themes, Plugins & Utilities",
            Self::Plugin => "Installed Plugin Commands",
            Self::Environment => "Environment Variables",
        }
    }
}

/// Extracted flag, option, or positional argument documentation from `clap::Arg`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpArgDoc {
    pub spec: String,
    pub aliases: Vec<String>,
    pub description: String,
    pub required: bool,
    pub default_value: Option<String>,
    pub possible_values: Vec<String>,
    pub is_positional: bool,
}

/// Extracted nested subcommand documentation (e.g. `tunr theme set`, `tunr plugin install`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpSubcommandDoc {
    pub full_name: String,
    pub usage: String,
    pub about: String,
    pub positionals: Vec<HelpArgDoc>,
    pub options: Vec<HelpArgDoc>,
}

/// Full documentation for a single help section / command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelpSection {
    pub id: String,
    pub sidebar_label: String,
    pub title: String,
    pub category: HelpCategory,
    pub aliases: Vec<String>,
    pub badge: Option<String>,
    pub about: String,
    pub usage: Option<String>,
    pub positionals: Vec<HelpArgDoc>,
    pub options: Vec<HelpArgDoc>,
    pub subcommands: Vec<HelpSubcommandDoc>,
    pub examples: Vec<(String, String)>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusPane {
    Content,
    Sidebar,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HelpAction {
    Quit,
}

struct RenderedDoc {
    width: usize,
    lines: Vec<Line<'static>>,
    plain_lines: Vec<String>,
    section_offsets: Vec<usize>,
}

/// Pure renderable state machine for `tunr help-tui`.
pub struct HelpAppState {
    sections: Vec<HelpSection>,
    focus: FocusPane,
    scroll: usize,
    viewport_height: usize,
    sidebar_state: ListState,
    rendered: Option<RenderedDoc>,
    search_editing: bool,
    search_input: String,
    search_query: String,
    search_matches: Vec<usize>,
    active_match_idx: Option<usize>,
    status_notice: Option<String>,
    pending_jump: Option<String>,
    theme: Theme,
    ascii: bool,
}

impl HelpAppState {
    /// Build a new help viewer state from active plugins, optional initial jump target,
    /// and resolved theme.
    pub fn new(
        plugins: &[PluginCommandMeta],
        initial_command: Option<&str>,
        theme: Theme,
        theme_warning: Option<String>,
    ) -> Self {
        Self::with_ascii(
            plugins,
            initial_command,
            theme,
            theme_warning,
            use_ascii_glyphs(),
        )
    }

    fn with_ascii(
        plugins: &[PluginCommandMeta],
        initial_command: Option<&str>,
        theme: Theme,
        theme_warning: Option<String>,
        ascii: bool,
    ) -> Self {
        let sections = build_help_sections(plugins);
        let mut sidebar_state = ListState::default();
        if !sections.is_empty() {
            sidebar_state.select(Some(0));
        }

        let mut pending_jump = None;
        let mut status_notice = theme_warning;
        if let Some(target) = initial_command.map(str::trim).filter(|s| !s.is_empty()) {
            if find_section_index(&sections, target).is_some() {
                pending_jump = Some(target.to_string());
            } else {
                status_notice = Some(format!(
                    "Unknown command '{target}' — showing full help reference"
                ));
            }
        }

        Self {
            sections,
            focus: FocusPane::Content,
            scroll: 0,
            viewport_height: 20,
            sidebar_state,
            rendered: None,
            search_editing: false,
            search_input: String::new(),
            search_query: String::new(),
            search_matches: Vec::new(),
            active_match_idx: None,
            status_notice,
            pending_jump,
            theme,
            ascii,
        }
    }

    /// Return all extracted help sections (exposed for tests and inspection).
    pub fn sections(&self) -> &[HelpSection] {
        &self.sections
    }

    /// Current vertical scroll offset (0-based line index).
    pub fn scroll_offset(&self) -> usize {
        self.scroll
    }

    /// Total wrapped line count at the last rendered width.
    pub fn total_lines(&self) -> usize {
        self.rendered.as_ref().map_or(0, |doc| doc.lines.len())
    }

    fn max_scroll(&self) -> usize {
        self.total_lines().saturating_sub(self.viewport_height.max(1))
    }

    fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.min(self.max_scroll());
    }

    fn ensure_rendered(&mut self, content_width: usize) {
        let width = content_width.max(24);
        let needs_rebuild = self
            .rendered
            .as_ref()
            .is_none_or(|doc| doc.width != width);

        if needs_rebuild {
            let prev_section = self.current_section_index();
            let was_at_top = self.scroll == 0;
            let doc = render_help_document(&self.sections, width, &self.theme, self.ascii);
            self.rendered = Some(doc);

            if let Some(target) = self.pending_jump.take() {
                if let Some(idx) = find_section_index(&self.sections, &target) {
                    self.jump_to_section(idx);
                }
            } else if !was_at_top {
                if let Some(doc) = &self.rendered
                    && let Some(&offset) = doc.section_offsets.get(prev_section)
                {
                    self.scroll = offset;
                }
            }

            if !self.search_query.is_empty() {
                self.recompute_search_matches(false);
            }
        } else if let Some(target) = self.pending_jump.take() {
            if let Some(idx) = find_section_index(&self.sections, &target) {
                self.jump_to_section(idx);
            }
        }

        self.clamp_scroll();
        self.sync_sidebar_to_scroll();
    }

    fn current_section_index(&self) -> usize {
        let Some(doc) = &self.rendered else {
            return self.sidebar_state.selected().unwrap_or(0);
        };
        let mut active = 0;
        for (idx, &offset) in doc.section_offsets.iter().enumerate() {
            if offset <= self.scroll {
                active = idx;
            } else {
                break;
            }
        }
        active
    }

    fn sync_sidebar_to_scroll(&mut self) {
        if self.focus == FocusPane::Content && !self.sections.is_empty() {
            let idx = self.current_section_index().min(self.sections.len() - 1);
            self.sidebar_state.select(Some(idx));
        }
    }

    fn jump_to_section(&mut self, idx: usize) {
        if self.sections.is_empty() {
            return;
        }
        let clamped = idx.min(self.sections.len() - 1);
        self.sidebar_state.select(Some(clamped));
        if let Some(doc) = &self.rendered
            && let Some(&offset) = doc.section_offsets.get(clamped)
        {
            self.scroll = offset.min(self.max_scroll());
        }
    }

    fn scroll_by(&mut self, delta: isize) {
        let max = self.max_scroll();
        if delta < 0 {
            self.scroll = self.scroll.saturating_sub(delta.unsigned_abs());
        } else {
            self.scroll = self.scroll.saturating_add(delta as usize).min(max);
        }
        self.sync_sidebar_to_scroll();
    }

    fn page_step(&self) -> isize {
        (self.viewport_height.saturating_sub(2).max(1)) as isize
    }

    fn recompute_search_matches(&mut self, jump_to_first: bool) {
        self.search_matches.clear();
        self.active_match_idx = None;
        let query = self.search_query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return;
        }
        if let Some(doc) = &self.rendered {
            for (idx, line) in doc.plain_lines.iter().enumerate() {
                if line.to_ascii_lowercase().contains(&query) {
                    self.search_matches.push(idx);
                }
            }
        }
        if let Some(&first_line) = self.search_matches.first() {
            if jump_to_first {
                // Prefer the first match at or after the current scroll position, wrapping if needed.
                let pos = self
                    .search_matches
                    .iter()
                    .position(|&line| line >= self.scroll)
                    .unwrap_or(0);
                self.active_match_idx = Some(pos);
                let target_line = self.search_matches[pos];
                self.scroll = target_line.saturating_sub(2).min(self.max_scroll());
                self.sync_sidebar_to_scroll();
            } else {
                let pos = self
                    .search_matches
                    .iter()
                    .position(|&line| line >= self.scroll)
                    .unwrap_or(0);
                self.active_match_idx = Some(pos);
                let _ = first_line;
            }
        }
    }

    fn jump_search_match(&mut self, forward: bool) {
        if self.search_matches.is_empty() {
            return;
        }
        let len = self.search_matches.len();
        let next_pos = match self.active_match_idx {
            Some(cur) if forward => (cur + 1) % len,
            Some(cur) => (cur + len - 1) % len,
            None if forward => 0,
            None => len - 1,
        };
        self.active_match_idx = Some(next_pos);
        let line = self.search_matches[next_pos];
        self.scroll = line.saturating_sub(2).min(self.max_scroll());
        self.sync_sidebar_to_scroll();
    }

    /// Handle a terminal key event, returning `Some(HelpAction::Quit)` when the user exits.
    pub fn handle_key(&mut self, key: KeyEvent, wide_layout: bool) -> Option<HelpAction> {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return None;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Some(HelpAction::Quit);
        }

        if self.search_editing {
            return self.handle_search_key(key);
        }

        // Global quit / search shortcuts
        match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => return Some(HelpAction::Quit),
            KeyCode::Esc => {
                if !self.search_query.is_empty() {
                    self.search_query.clear();
                    self.search_input.clear();
                    self.search_matches.clear();
                    self.active_match_idx = None;
                    return None;
                }
                return Some(HelpAction::Quit);
            }
            KeyCode::Char('/') => {
                self.search_editing = true;
                self.search_input = self.search_query.clone();
                self.focus = FocusPane::Content;
                return None;
            }
            KeyCode::Char('n') => {
                self.jump_search_match(true);
                return None;
            }
            KeyCode::Char('N') => {
                self.jump_search_match(false);
                return None;
            }
            _ => {}
        }

        if !wide_layout && self.focus == FocusPane::Sidebar {
            self.focus = FocusPane::Content;
        }

        match self.focus {
            FocusPane::Content => self.handle_content_key(key, wide_layout),
            FocusPane::Sidebar => self.handle_sidebar_key(key),
        }
        None
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> Option<HelpAction> {
        match key.code {
            KeyCode::Enter => {
                self.search_editing = false;
                self.search_query = self.search_input.trim().to_string();
                self.recompute_search_matches(true);
            }
            KeyCode::Esc => {
                self.search_editing = false;
                self.search_input = self.search_query.clone();
            }
            KeyCode::Backspace => {
                self.search_input.pop();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.search_input.clear();
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.search_input.push(ch);
            }
            _ => {}
        }
        None
    }

    fn handle_content_key(&mut self, key: KeyEvent, wide_layout: bool) {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    let cur = self.current_section_index();
                    self.jump_to_section(cur.saturating_sub(1));
                } else {
                    self.scroll_by(-1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    let cur = self.current_section_index();
                    self.jump_to_section(cur.saturating_add(1));
                } else {
                    self.scroll_by(1);
                }
            }
            KeyCode::PageUp | KeyCode::Char('b') => {
                self.scroll_by(-self.page_step());
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.scroll_by(self.page_step());
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.scroll_by(-(self.page_step() / 2).max(1));
            }
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.scroll_by((self.page_step() / 2).max(1));
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.scroll = 0;
                self.sync_sidebar_to_scroll();
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.scroll = self.max_scroll();
                self.sync_sidebar_to_scroll();
            }
            KeyCode::Char('[') => {
                let cur = self.current_section_index();
                self.jump_to_section(cur.saturating_sub(1));
            }
            KeyCode::Char(']') => {
                let cur = self.current_section_index();
                self.jump_to_section(cur.saturating_add(1));
            }
            KeyCode::Tab | KeyCode::BackTab | KeyCode::Left if wide_layout => {
                self.focus = FocusPane::Sidebar;
            }
            _ => {}
        }
    }

    fn handle_sidebar_key(&mut self, key: KeyEvent) {
        let len = self.sections.len();
        if len == 0 {
            self.focus = FocusPane::Content;
            return;
        }
        let cur = self.sidebar_state.selected().unwrap_or(0);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.jump_to_section(cur.saturating_sub(1));
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.jump_to_section((cur + 1).min(len - 1));
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.jump_to_section(0);
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.jump_to_section(len - 1);
            }
            KeyCode::PageUp => {
                self.jump_to_section(cur.saturating_sub(8));
            }
            KeyCode::PageDown => {
                self.jump_to_section((cur + 8).min(len - 1));
            }
            KeyCode::Enter | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => {
                self.jump_to_section(cur);
                self.focus = FocusPane::Content;
            }
            _ => {}
        }
    }

    /// Render the interactive help TUI into `frame`.
    pub fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        paint_background(frame, area, &self.theme);

        let chunks = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(5),
            Constraint::Length(2),
        ])
        .split(area);

        let wide = chunks[1].width >= SIDEBAR_MIN_WIDTH;
        let (sidebar_area, content_area) = if wide {
            let cols = Layout::horizontal([
                Constraint::Length(SIDEBAR_WIDTH),
                Constraint::Min(40),
            ])
            .split(chunks[1]);
            (Some(cols[0]), cols[1])
        } else {
            (None, chunks[1])
        };

        // Account for block borders (2) + 1 column reserved for scrollbar + 1 padding col.
        let inner_width = content_area.width.saturating_sub(4) as usize;
        let inner_height = content_area.height.saturating_sub(2) as usize;
        self.viewport_height = inner_height.max(1);
        self.ensure_rendered(inner_width);

        self.render_header(frame, chunks[0]);
        if let Some(sb_area) = sidebar_area {
            self.render_sidebar(frame, sb_area);
        }
        self.render_content(frame, content_area);
        self.render_footer(frame, chunks[2], wide);
    }

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let current = self
            .sections
            .get(self.current_section_index())
            .map(|s| s.title.as_str())
            .unwrap_or("Overview");

        let total = self.total_lines();
        let max_scroll = self.max_scroll();
        let pct = if max_scroll == 0 {
            100
        } else {
            ((self.scroll * 100) / max_scroll).min(100)
        };

        let sep = if self.ascii { " | " } else { " · " };
        let version = env!("CARGO_PKG_VERSION");

        let mut spans = vec![
            Span::styled(
                format!(" Tunr v{version} Help Reference"),
                self.theme.accent_bold_style(),
            ),
            Span::styled(sep, self.theme.muted_style()),
            Span::styled(current, self.theme.emphasis_bold_style()),
            Span::styled(sep, self.theme.muted_style()),
            Span::styled(
                format!("Line {}/{} ({pct}%)", (self.scroll + 1).min(total.max(1)), total),
                self.theme.secondary_style(),
            ),
        ];

        if !self.search_query.is_empty() {
            spans.push(Span::styled(sep, self.theme.muted_style()));
            let match_info = if self.search_matches.is_empty() {
                format!("Search '{}': no matches", self.search_query)
            } else {
                let idx = self.active_match_idx.map_or(1, |i| i + 1);
                format!(
                    "Search '{}': {idx}/{}",
                    self.search_query,
                    self.search_matches.len()
                )
            };
            let style = if self.search_matches.is_empty() {
                self.theme.warning_style()
            } else {
                self.theme.playing_bold_style()
            };
            spans.push(Span::styled(match_info, style));
        }

        let block = Block::bordered()
            .border_type(border_type(self.ascii))
            .border_style(self.theme.border_style(false))
            .style(self.theme.base_style());

        let header = Paragraph::new(Line::from(spans)).block(block);
        frame.render_widget(header, area);
    }

    fn render_sidebar(&mut self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == FocusPane::Sidebar;
        let inner_w = area.width.saturating_sub(4) as usize;

        let items: Vec<ListItem<'_>> = self
            .sections
            .iter()
            .map(|sec| {
                let prefix = match sec.category {
                    HelpCategory::Plugin => "+ ",
                    HelpCategory::Overview | HelpCategory::Environment => "* ",
                    _ => "  ",
                };
                let label = truncate_to_width(&format!("{prefix}{}", sec.sidebar_label), inner_w);
                let style = match sec.category {
                    HelpCategory::Plugin => self.theme.accent_secondary_style(),
                    HelpCategory::Overview | HelpCategory::Environment => {
                        self.theme.emphasis_style()
                    }
                    _ => self.theme.secondary_style(),
                };
                ListItem::new(Line::from(Span::styled(label, style)))
            })
            .collect();

        let title = if focused {
            " Commands [Active] "
        } else {
            " Commands (Tab) "
        };
        let block = Block::bordered()
            .title(Span::styled(title, self.theme.pane_title_style(focused)))
            .border_type(border_type(self.ascii))
            .border_style(self.theme.border_style(focused))
            .style(self.theme.base_style());

        let highlight_sym = if self.ascii { "> " } else { "▸ " };
        let list = List::new(items)
            .block(block)
            .highlight_symbol(highlight_sym)
            .highlight_spacing(HighlightSpacing::Always)
            .highlight_style(list_highlight_style(&self.theme, focused));

        frame.render_stateful_widget(list, area, &mut self.sidebar_state);
    }

    fn render_content(&self, frame: &mut Frame, area: Rect) {
        let focused = self.focus == FocusPane::Content;
        let title = if focused {
            " Detailed Reference (↑/↓ Scroll) "
        } else {
            " Detailed Reference "
        };
        let block = Block::bordered()
            .title(Span::styled(title, self.theme.pane_title_style(focused)))
            .border_type(border_type(self.ascii))
            .border_style(self.theme.border_style(focused))
            .style(self.theme.base_style());

        let inner = block.inner(area);
        frame.render_widget(block, area);

        if inner.width < 2 || inner.height == 0 {
            return;
        }

        let text_area = Rect {
            x: inner.x,
            y: inner.y,
            width: inner.width.saturating_sub(1),
            height: inner.height,
        };
        let scrollbar_area = Rect {
            x: inner.x + inner.width.saturating_sub(1),
            y: inner.y,
            width: 1,
            height: inner.height,
        };

        let Some(doc) = &self.rendered else {
            return;
        };

        let start = self.scroll.min(doc.lines.len());
        let end = (start + inner.height as usize).min(doc.lines.len());
        let active_match_line = self
            .active_match_idx
            .and_then(|idx| self.search_matches.get(idx).copied());

        let mut visible: Vec<Line<'static>> = Vec::with_capacity(end.saturating_sub(start));
        for (line_idx, line) in doc.lines[start..end].iter().enumerate() {
            let abs_idx = start + line_idx;
            if active_match_line == Some(abs_idx) {
                visible.push(line.clone().patch_style(self.theme.focused_selection_style()));
            } else if !self.search_query.is_empty()
                && self.search_matches.binary_search(&abs_idx).is_ok()
            {
                visible.push(line.clone().patch_style(self.theme.unfocused_selection_style()));
            } else {
                visible.push(line.clone());
            }
        }

        let para = Paragraph::new(visible).style(self.theme.base_style());
        frame.render_widget(para, text_area);

        // Render vertical scrollbar alongside the content.
        let mut sb_state = ScrollbarState::new(self.max_scroll().saturating_add(1))
            .position(self.scroll)
            .viewport_content_length(inner.height as usize);
        let scrollbar = if self.ascii {
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(Some("^"))
                .end_symbol(Some("v"))
                .track_symbol(Some("|"))
                .thumb_symbol("#")
                .style(self.theme.muted_style())
                .thumb_style(self.theme.accent_style())
        } else {
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(Some("▲"))
                .end_symbol(Some("▼"))
                .track_symbol(Some("│"))
                .thumb_symbol("█")
                .style(self.theme.muted_style())
                .thumb_style(self.theme.accent_style())
        };
        frame.render_stateful_widget(scrollbar, scrollbar_area, &mut sb_state);
    }

    fn render_footer(&self, frame: &mut Frame, area: Rect, wide: bool) {
        if self.search_editing {
            let prompt = Line::from(vec![
                Span::styled(" Search: ", self.theme.accent_bold_style()),
                Span::styled(self.search_input.clone(), self.theme.emphasis_style()),
                Span::styled(" ", self.theme.cursor_style()),
                Span::styled(
                    "   (Enter: jump  Esc: cancel  Ctrl+U: clear)",
                    self.theme.muted_style(),
                ),
            ]);
            let bar = Paragraph::new(prompt).style(self.theme.base_style());
            frame.render_widget(bar, area);
            return;
        }

        let controls = if wide {
            if self.focus == FocusPane::Sidebar {
                " ↑/↓ Select command  Enter/→/Tab Focus help  / Search  q Quit "
            } else {
                " ↑/↓ Scroll  PgUp/PgDn Page  [/] Prev/Next Cmd  Home/End Top/Bottom  Tab Index  / Search  n/N Match  q Quit "
            }
        } else {
            " ↑/↓ Scroll  PgUp/PgDn Page  [/] Prev/Next Cmd  Home/End Top/Bottom  / Search  n/N Match  q Quit "
        };

        let mut lines = vec![Line::from(Span::styled(
            truncate_to_width(controls, area.width as usize),
            self.theme.secondary_style(),
        ))];

        if let Some(notice) = &self.status_notice {
            lines.push(Line::from(Span::styled(
                truncate_to_width(&format!(" Note: {notice}"), area.width as usize),
                self.theme.warning_style(),
            )));
        }

        let footer = Paragraph::new(lines)
            .alignment(Alignment::Left)
            .style(self.theme.base_style());
        frame.render_widget(footer, area);
    }
}

/// Launch the interactive `tunr help-tui` terminal session.
pub async fn run_help_tui(
    plugins: &[PluginCommandMeta],
    initial_command: Option<String>,
    theme: Theme,
    theme_warning: Option<String>,
) -> Result<()> {
    let mut session = TerminalSession::enter()?;
    let mut events = EventStream::new();
    let mut signals = ShutdownSignals::new()?;
    let mut tick = tokio::time::interval(TUI_TICK_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut state = HelpAppState::new(plugins, initial_command.as_deref(), theme, theme_warning);

    loop {
        let mut wide_layout = false;
        session.terminal_mut().draw(|frame| {
            wide_layout = frame.area().width >= SIDEBAR_MIN_WIDTH;
            state.render(frame);
        })?;

        tokio::select! {
            _ = signals.recv() => break,
            _ = tick.tick() => {}
            maybe_ev = events.next() => {
                match maybe_ev {
                    Some(Ok(Event::Key(key))) => {
                        if matches!(state.handle_key(key, wide_layout), Some(HelpAction::Quit)) {
                            break;
                        }
                    }
                    Some(Ok(Event::Resize(_, _))) => {}
                    Some(Ok(_)) => {}
                    Some(Err(err)) => return Err(err.into()),
                    None => break,
                }
            }
        }
    }

    Ok(())
}

/// Find a section index matching a command name, section ID, or command alias (case-insensitive).
fn find_section_index(sections: &[HelpSection], query: &str) -> Option<usize> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return None;
    }
    // Exact match on ID or alias first
    sections.iter().position(|sec| {
        sec.id.eq_ignore_ascii_case(&q)
            || sec.sidebar_label.eq_ignore_ascii_case(&q)
            || sec.aliases.iter().any(|a| a.eq_ignore_ascii_case(&q))
    })
}

/// Build all detailed help sections from the live `clap::Command` definition plus curated guides.
pub fn build_help_sections(plugins: &[PluginCommandMeta]) -> Vec<HelpSection> {
    let mut root = build_clap_command(plugins);
    root.build();

    let plugin_map: HashMap<&str, &PluginCommandMeta> = plugins
        .iter()
        .map(|meta| (meta.name.as_str(), meta))
        .collect();

    let mut sub_map: HashMap<String, &clap::Command> = HashMap::new();
    let mut discovered_order: Vec<String> = Vec::new();
    for sub in root.get_subcommands() {
        let name = sub.get_name();
        if sub.is_hide_set() || name == "help" {
            continue;
        }
        sub_map.insert(name.to_string(), sub);
        discovered_order.push(name.to_string());
    }

    let mut sections = Vec::new();
    sections.push(build_overview_section(&root));

    let ordered_builtins: &[(&str, HelpCategory)] = &[
        // Playback & Transport
        ("tui", HelpCategory::Playback),
        ("play", HelpCategory::Playback),
        ("pause", HelpCategory::Playback),
        ("resume", HelpCategory::Playback),
        ("stop", HelpCategory::Playback),
        ("next", HelpCategory::Playback),
        ("prev", HelpCategory::Playback),
        ("rewind", HelpCategory::Playback),
        ("advance", HelpCategory::Playback),
        ("volume", HelpCategory::Playback),
        ("status", HelpCategory::Playback),
        // Library & Playlists
        ("init", HelpCategory::Library),
        ("add", HelpCategory::Library),
        ("create", HelpCategory::Library),
        ("delete", HelpCategory::Library),
        ("list", HelpCategory::Library),
        ("update", HelpCategory::Library),
        // Search, Preview & Download
        ("search", HelpCategory::Media),
        ("preview", HelpCategory::Media),
        ("download", HelpCategory::Media),
        // Themes, Plugins & Utilities
        ("theme", HelpCategory::Config),
        ("plugin", HelpCategory::Config),
        ("daemon", HelpCategory::Config),
        ("help-tui", HelpCategory::Config),
        ("version", HelpCategory::Config),
    ];

    let mut emitted = std::collections::HashSet::new();
    for &(name, category) in ordered_builtins {
        if let Some(&sub) = sub_map.get(name) {
            sections.push(extract_command_section(sub, category, None));
            emitted.insert(name.to_string());
        }
    }

    // Any remaining built-in commands not explicitly ordered above
    for name in &discovered_order {
        if !emitted.contains(name) && !plugin_map.contains_key(name.as_str()) {
            if let Some(&sub) = sub_map.get(name) {
                sections.push(extract_command_section(sub, HelpCategory::Config, None));
                emitted.insert(name.clone());
            }
        }
    }

    // Dynamically discovered active plugin commands
    for name in &discovered_order {
        if !emitted.contains(name)
            && let Some(&meta) = plugin_map.get(name.as_str())
            && let Some(&sub) = sub_map.get(name)
        {
            sections.push(extract_command_section(sub, HelpCategory::Plugin, Some(meta)));
            emitted.insert(name.clone());
        }
    }

    sections.push(build_environment_section());
    sections
}

fn build_overview_section(root: &clap::Command) -> HelpSection {
    let about = root
        .get_about()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "Command-line music player with interactive TUI".to_string());

    HelpSection {
        id: "overview".to_string(),
        sidebar_label: "Overview".to_string(),
        title: "Overview & Global Usage".to_string(),
        category: HelpCategory::Overview,
        aliases: Vec::new(),
        badge: Some(format!("v{}", env!("CARGO_PKG_VERSION"))),
        about: format!(
            "{about}. Tunr runs playback in a lightweight background daemon, integrates yt-dlp for search/preview/download, supports colored ASCII/half-block video previews, and loads native shared-library plugins."
        ),
        usage: Some("tunr [COMMAND] [OPTIONS]".to_string()),
        positionals: Vec::new(),
        options: vec![
            HelpArgDoc {
                spec: "-h, --help".to_string(),
                aliases: Vec::new(),
                description: "Print concise CLI help for `tunr` or any subcommand (`tunr <cmd> --help`)".to_string(),
                required: false,
                default_value: None,
                possible_values: Vec::new(),
                is_positional: false,
            },
            HelpArgDoc {
                spec: "-V, --version".to_string(),
                aliases: Vec::new(),
                description: "Print the installed Tunr version and exit".to_string(),
                required: false,
                default_value: None,
                possible_values: Vec::new(),
                is_positional: false,
            },
        ],
        subcommands: Vec::new(),
        examples: vec![
            ("tunr init ~/Music/tunr".to_string(), "Initialize a workspace before managing your library".to_string()),
            ("tunr".to_string(), "Launch the interactive player TUI (same as `tunr tui`)".to_string()),
            ("tunr help-tui preview".to_string(), "Open this interactive help viewer directly at `preview`".to_string()),
            ("tunr search \"lofi\"".to_string(), "Search YouTube interactively (p: preview, d: download, l: queue)".to_string()),
            ("tunr preview <URL>".to_string(), "Stream audio & colored ASCII video without downloading".to_string()),
        ],
        notes: vec![
            "Workspace-optional commands (`init`, `version`, `help-tui`, `preview`, `theme`, `plugin`, and `search` without saving defaults or downloading) work even before running `tunr init`.".to_string(),
            "Scroll this page with ↑/↓ or j/k, page with PgUp/PgDn, jump between commands with [/] or Tab, and search any flag or term with `/`.".to_string(),
        ],
    }
}

fn build_environment_section() -> HelpSection {
    let vars = vec![
        (
            "TUNR_HOME",
            "Override the global configuration root directory (contains workspace pointer, global themes.json, and global plugins/).",
        ),
        (
            "TUNR_DEST",
            "Override the default download destination directory for `tunr download` and `tunr search -d` (takes precedence over workspace config).",
        ),
        (
            "TUNR_SEARCH_LIMIT",
            "Default maximum search result count (1..=100) for `tunr search` when `-n`/`--limit` is omitted.",
        ),
        (
            "TUNR_SEARCH_PROVIDER",
            "Default search provider (`youtube` or `soundcloud`) for `tunr search` when `-p`/`--provider` is omitted.",
        ),
        (
            "TUNR_SEARCH_FORMAT",
            "Default download format (`mp3`, `mp4`, `flac`, `m4a`, `ogg`, `wav`, `aac`) for `tunr search -d` when `-f` is omitted.",
        ),
        (
            "TUNR_PLUGIN_PATH",
            "Path-separated list of directories (`:` on Unix, `;` on Windows) scanned with highest priority for native plugin shared libraries.",
        ),
        (
            "TUNR_ASCII",
            "Set to `1` or `true` to render pure-ASCII borders, progress bars, and spinners across all Tunr TUIs.",
        ),
        (
            "NO_COLOR",
            "When set (non-empty), `tunr preview` defaults to monochrome `ascii` video mode unless `--video-mode` is passed explicitly.",
        ),
    ];

    HelpSection {
        id: "env".to_string(),
        sidebar_label: "Env Variables".to_string(),
        title: "Environment Variables".to_string(),
        category: HelpCategory::Environment,
        aliases: vec!["environment".to_string()],
        badge: None,
        about: "Environment variables recognized by Tunr across CLI commands, TUIs, search/download workflows, and plugin discovery.".to_string(),
        usage: None,
        positionals: Vec::new(),
        options: vars
            .into_iter()
            .map(|(name, desc)| HelpArgDoc {
                spec: name.to_string(),
                aliases: Vec::new(),
                description: desc.to_string(),
                required: false,
                default_value: None,
                possible_values: Vec::new(),
                is_positional: false,
            })
            .collect(),
        subcommands: Vec::new(),
        examples: vec![
            ("TUNR_ASCII=1 tunr".to_string(), "Launch the TUI using plain ASCII borders and icons".to_string()),
            ("TUNR_DEST=~/Music/inbox tunr download".to_string(), "Download the queued list into a custom directory".to_string()),
            ("TUNR_PLUGIN_PATH=./target/debug tunr plugin list".to_string(), "Load plugins directly from a local build directory".to_string()),
        ],
        notes: Vec::new(),
    }
}

fn extract_command_section(
    sub: &clap::Command,
    category: HelpCategory,
    plugin_meta: Option<&PluginCommandMeta>,
) -> HelpSection {
    let name = sub.get_name().to_string();
    let aliases: Vec<String> = sub.get_visible_aliases().map(str::to_string).collect();
    let about = sub
        .get_long_about()
        .or_else(|| sub.get_about())
        .map(|s| s.to_string())
        .unwrap_or_default();

    let usage = format_clap_usage(sub, &format!("tunr {name}"));
    let (positionals, options) = extract_args(sub);

    let mut subcommands = Vec::new();
    for child in sub.get_subcommands() {
        if child.is_hide_set() || child.get_name() == "help" {
            continue;
        }
        let child_name = child.get_name();
        let full_name = format!("tunr {name} {child_name}");
        let child_usage = format_clap_usage(child, &full_name);
        let child_about = child
            .get_long_about()
            .or_else(|| child.get_about())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let (child_pos, child_opts) = extract_args(child);
        subcommands.push(HelpSubcommandDoc {
            full_name,
            usage: child_usage,
            about: child_about,
            positionals: child_pos,
            options: child_opts,
        });
    }

    let (curated_examples, curated_notes) = curated_command_extras(&name);
    let badge = plugin_meta.map(|meta| format!("plugin: {}", meta.plugin_name));

    HelpSection {
        id: name.clone(),
        sidebar_label: name.clone(),
        title: format!("tunr {name}"),
        category,
        aliases,
        badge,
        about,
        usage: Some(usage),
        positionals,
        options,
        subcommands,
        examples: curated_examples
            .into_iter()
            .map(|(c, d)| (c.to_string(), d.to_string()))
            .collect(),
        notes: curated_notes.into_iter().map(str::to_string).collect(),
    }
}

fn format_clap_usage(cmd: &clap::Command, fallback_prefix: &str) -> String {
    let rendered = cmd.clone().render_usage().to_string();
    let stripped = rendered
        .trim()
        .strip_prefix("Usage:")
        .map(str::trim)
        .unwrap_or_else(|| rendered.trim());
    if stripped.is_empty() {
        fallback_prefix.to_string()
    } else if stripped.starts_with("tunr ") || stripped == "tunr" {
        stripped.to_string()
    } else {
        // `sub.render_usage()` omits the parent binary prefix ("tunr"); prepend cleanly.
        let sub_name = cmd.get_name();
        if let Some(rest) = stripped.strip_prefix(sub_name) {
            format!("{fallback_prefix}{rest}")
        } else {
            format!("{fallback_prefix} {stripped}")
        }
    }
}

fn extract_args(cmd: &clap::Command) -> (Vec<HelpArgDoc>, Vec<HelpArgDoc>) {
    let mut positionals = Vec::new();
    let mut options = Vec::new();

    for arg in cmd.get_arguments() {
        if arg.is_hide_set() {
            continue;
        }
        let id = arg.get_id().as_str();
        if id == "help" || id == "version" {
            continue;
        }
        let doc = extract_single_arg(arg);
        if doc.is_positional {
            positionals.push(doc);
        } else {
            options.push(doc);
        }
    }

    (positionals, options)
}

fn extract_single_arg(arg: &Arg) -> HelpArgDoc {
    let is_positional = arg.is_positional();
    let takes_value = !matches!(
        arg.get_action(),
        ArgAction::SetTrue | ArgAction::SetFalse | ArgAction::Count | ArgAction::Help | ArgAction::Version
    );

    let val_placeholder = arg
        .get_value_names()
        .filter(|names| !names.is_empty())
        .map(|names| {
            names
                .iter()
                .map(|n| format!("<{n}>"))
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_else(|| format!("<{}>", arg.get_id().as_str().to_ascii_uppercase()));

    let spec = if is_positional {
        let mut s = val_placeholder;
        if let Some(range) = arg.get_num_args()
            && range.max_values() > 1
        {
            s.push_str("...");
        }
        s
    } else {
        let mut parts = Vec::new();
        if let Some(short) = arg.get_short() {
            parts.push(format!("-{short}"));
        }
        if let Some(long) = arg.get_long() {
            parts.push(format!("--{long}"));
        }
        let mut s = parts.join(", ");
        if takes_value {
            s.push(' ');
            s.push_str(&val_placeholder);
        }
        s
    };

    let aliases: Vec<String> = arg
        .get_visible_aliases()
        .into_iter()
        .flatten()
        .map(|a| format!("--{a}"))
        .collect();

    let description = arg
        .get_long_help()
        .or_else(|| arg.get_help())
        .map(|s| s.to_string())
        .unwrap_or_default();

    let default_vals = arg.get_default_values();
    let default_value = if !default_vals.is_empty() && takes_value {
        Some(
            default_vals
                .iter()
                .map(|v| v.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(", "),
        )
    } else {
        None
    };

    let possible_values: Vec<String> = arg
        .get_possible_values()
        .into_iter()
        .filter(|pv| !pv.is_hide_set())
        .map(|pv| pv.get_name().to_string())
        .collect();

    HelpArgDoc {
        spec,
        aliases,
        description,
        required: arg.is_required_set(),
        default_value,
        possible_values,
        is_positional,
    }
}

/// Curated real-world usage examples and behavioral notes for each built-in command.
fn curated_command_extras(name: &str) -> (Vec<(&'static str, &'static str)>, Vec<&'static str>) {
    match name {
        "init" => (
            vec![
                ("tunr init ~/Music/tunr", "Create workspace config, library index, playlists, music, and plugins folders"),
            ],
            vec![
                "Re-running `tunr init <new-path>` switches the active workspace pointer and shuts down any running daemon cleanly.",
            ],
        ),
        "tui" => (
            vec![
                ("tunr", "Launch the interactive player TUI (default when no subcommand is passed)"),
                ("tunr tui", "Explicitly launch the interactive player TUI"),
            ],
            vec![
                "TUI Controls: Tab switch pane | ↑/↓ navigate | Enter play | Space pause/resume | ←/→ seek ±5s | n/p next/prev | -/+ volume | s stop | r cycle mode | l toggle loop | a add | d delete | / filter | q quit.",
            ],
        ),
        "play" => (
            vec![
                ("tunr play", "Resume currently paused playback"),
                ("tunr play \"Bohemian Rhapsody\"", "Play a matching song from your library"),
                ("tunr play \"Chill\" shuffle -l true", "Play playlist `Chill` in shuffle mode with looping enabled"),
                ("tunr play \"Chill[3]\"", "Start playlist `Chill` at its 3rd track (1-based index)"),
                ("tunr play -i 4", "Play song #4 from `tunr list songs`"),
                ("tunr play \"Drive\" --song --artist \"Incubus\"", "Disambiguate duplicate song titles by artist"),
            ],
            vec![
                "Modes: `in-order` (default), `shuffle`, `reverse`.",
                "Supports `<playlist>[<index>]` syntax for starting at a 1-based track inside a playlist.",
            ],
        ),
        "add" => (
            vec![
                ("tunr add ~/Music/song.mp3", "Import a single audio file into the library"),
                ("tunr add -f ~/Music/Albums", "Recursively scan a folder for supported audio files"),
                ("tunr add -p Favorites ~/Music/song.mp3", "Import a file and add it to playlist `Favorites`"),
                ("tunr add -p -e Favorites \"Song Title\"", "Add an existing library song to playlist `Favorites`"),
                ("tunr add -e 3 -p Favorites", "Add library song #3 to playlist `Favorites`"),
            ],
            vec![
                "Supported audio formats: mp3, flac, wav, ogg, m4a, aac, mp4.",
                "Both `add -p -e <PLAYLIST> <SONG>` and `add -e <SONG> -p <PLAYLIST>` (plus `-pe`/`-ep`) are accepted.",
            ],
        ),
        "create" => (
            vec![
                ("tunr create \"Roadtrip\" songs=\"Song A, Song B\"", "Create a playlist from a comma-separated list of library songs"),
                ("tunr create \"Mix\" -s \"Song, With Comma\" -s 5", "Create a playlist using repeatable literal `-s` flags and 1-based song indices"),
            ],
            vec![
                "Inside `songs=...`, escape literal commas with `\\,` or wrap titles in CSV quotes `\"...\"`.",
                "Multiple `songs=` tokens and `-s`/`--song` flags can be interleaved in exact playback order.",
            ],
        ),
        "delete" => (
            vec![
                ("tunr delete \"Old Song\" -s", "Remove a song from the library index"),
                ("tunr delete \"Temp Playlist\" -p", "Delete a playlist from the library"),
                ("tunr delete -p \"Favorites[2]\"", "Remove only the 2nd track (1-based) from playlist `Favorites`"),
            ],
            vec![
                "Never deletes audio files from disk — only removes entries from Tunr's library index and playlists.",
            ],
        ),
        "list" => (
            vec![
                ("tunr list", "List all indexed songs and playlists with 1-based numbers"),
                ("tunr list songs", "List only indexed songs"),
                ("tunr list playlists", "List only playlists"),
            ],
            vec![],
        ),
        "update" => (
            vec![("tunr update", "Rescan workspace and download directory for new, moved, or deleted audio files")],
            vec![
                "Automatically skips internal `config/`, `playlists/`, `plugins/`, and `.tunr-dl-tmp` folders.",
                "Relinks moved/renamed files in place while preserving song IDs and playlist memberships.",
            ],
        ),
        "rewind" => (
            vec![
                ("tunr rewind", "Restart the current track from 00:00"),
                ("tunr rewind 15", "Seek backward by 15 seconds"),
            ],
            vec![],
        ),
        "advance" => (
            vec![("tunr advance 30", "Seek forward by 30 seconds")],
            vec![],
        ),
        "volume" => (
            vec![
                ("tunr volume", "Display the current playback volume (0-100)"),
                ("tunr volume 65", "Set playback volume to 65% and persist it in workspace config"),
            ],
            vec![],
        ),
        "status" => (
            vec![("tunr status", "Print current playback state, track, progress, mode, loop flag, and volume")],
            vec![],
        ),
        "pause" => (vec![("tunr pause", "Pause active playback")], vec![]),
        "resume" => (vec![("tunr resume", "Resume paused playback")], vec![]),
        "stop" => (vec![("tunr stop", "Stop playback and clear active track position")], vec![]),
        "next" => (vec![("tunr next", "Skip to the next track in the active queue")], vec![]),
        "prev" => (vec![("tunr prev", "Return to the previous track in the active queue")], vec![]),
        "search" => (
            vec![
                ("tunr search \"lofi beats\"", "Open interactive Search TUI on the default provider"),
                ("tunr search -d -f flac \"jazz piano\"", "Search and download selected result directly as FLAC"),
                ("tunr search -l \"synthwave\"", "Search and queue selected results into `config/download-list.link`"),
                ("tunr search -p soundcloud -n 20 \"ambient\"", "Search SoundCloud for 20 results"),
                ("tunr search -pd youtube -fd mp3 --set-limit 15", "Persist default provider, download format, and result limit"),
                ("tunr search --no-tui \"beethoven\"", "Print search results to stdout without launching the TUI"),
            ],
            vec![
                "Search TUI shortcuts: Enter default action (copy / download with -d / queue with -l) | p preview | d download | l queue to download list | / new query | q quit.",
                "Single-dash shorthand flags `-pd`, `-fd`, and `-format-default` are also supported.",
            ],
        ),
        "preview" => (
            vec![
                ("tunr preview \"https://youtu.be/...\"", "Stream audio & colored ASCII video at 30 fps without downloading"),
                ("tunr preview -r 720 --video-mode halfblock <URL>", "Stream 720p video using 2x-resolution Unicode half-blocks (`▀`)"),
                ("tunr preview --audio-only \"https://soundcloud.com/...\"", "Stream audio only with the live PCM bar visualizer"),
                ("tunr preview --start 60 ~/Videos/concert.mp4", "Preview a local video or audio file starting at 01:00"),
            ],
            vec![
                "Preview TUI controls: ←/→ seek ±5s | Shift+←/→ seek ±15s | Space pause/resume/replay | -/+ volume | ↑/↓ or [/] or r adjust resolution slider (360p/480p/720p) | v toggle video | m cycle render mode | c cycle color depth | q quit.",
                "Automatically pauses the Tunr playback daemon during preview and restores it on exit.",
            ],
        ),
        "download" => (
            vec![
                ("tunr download", "Download all URLs queued in `config/download-list.link` and clear succeeded entries"),
                ("tunr download -f flac -p Favorites", "Download the queued list as FLAC and add tracks to `Favorites`"),
                ("tunr download \"https://youtu.be/...\"", "Download a single URL as MP3 and index into the library"),
                ("tunr download queue.link -j 6", "Batch download a `.link` file with 6 concurrent workers"),
                ("tunr download --set-dest ~/Music/Downloads", "Persist the default download destination directory"),
            ],
            vec![
                "`.link` files support comments (`#`), fallback chains (`<primary> || <fallback>`), and sequential dependencies (`<first> && <second>`).",
                "Zero-arg `tunr download` removes succeeded entries atomically, keeps only failed entries on partial failure, preserves concurrent additions, and never clears on cancel (`q`/`Ctrl+C`).",
            ],
        ),
        "theme" => (
            vec![
                ("tunr theme list", "List all built-in and user-defined themes"),
                ("tunr theme set rose-pine", "Switch all Tunr TUIs to the Rosé Pine theme"),
                ("tunr theme current", "Display the currently active theme name"),
                ("tunr theme path", "Print the active `themes.json` file path for custom theme editing"),
            ],
            vec![
                "Built-in themes: `tunr-dark`, `tunr-light`, `rose-pine`, `nord`, `dracula`.",
            ],
        ),
        "plugin" => (
            vec![
                ("tunr plugin list --all", "List all discovered, disabled, shadowed, and failed plugins with diagnostics"),
                ("tunr plugin install ./libmy_plugin.so", "Validate ABI & install a shared-library plugin into the active workspace"),
                ("tunr plugin install --global --force ./my_plugin.dll", "Install or overwrite a plugin globally across workspaces"),
                ("tunr plugin disable my-plugin", "Disable a plugin without removing its binary"),
                ("tunr plugin info my-plugin", "Inspect plugin version, commands, flags, path, and diagnostics"),
            ],
            vec![
                "Discovery precedence: `TUNR_PLUGIN_PATH` > `<workspace>/plugins/` > `<global-config>/plugins/`.",
                "Disabled or broken plugin commands show actionable hints when invoked.",
            ],
        ),
        "daemon" => (
            vec![("tunr daemon stop", "Gracefully stop the running background playback daemon")],
            vec![],
        ),
        "help-tui" => (
            vec![
                ("tunr help-tui", "Open the full interactive scrollable help page"),
                ("tunr help-tui preview", "Open the interactive help page jumped directly to `tunr preview`"),
            ],
            vec![
                "Dynamically includes all built-in commands, nested subcommands, flags, and any active plugin commands.",
            ],
        ),
        "version" => (
            vec![("tunr version", "Print Tunr's installed version")],
            vec![],
        ),
        _ => (vec![], vec![]),
    }
}

struct DocLines {
    lines: Vec<Line<'static>>,
    plain_lines: Vec<String>,
}

impl DocLines {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            plain_lines: Vec::new(),
        }
    }

    fn push(&mut self, line: Line<'static>) {
        let plain: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        self.plain_lines.push(plain);
        self.lines.push(line);
    }

    fn len(&self) -> usize {
        self.lines.len()
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

/// Render all sections into wrapped `Line<'static>` rows for `content_width`.
fn render_help_document(
    sections: &[HelpSection],
    width: usize,
    theme: &Theme,
    ascii: bool,
) -> RenderedDoc {
    let mut doc = DocLines::new();
    let mut section_offsets: Vec<usize> = Vec::with_capacity(sections.len());

    let rule_char = if ascii { '=' } else { '━' };
    let sub_rule_char = if ascii { '-' } else { '─' };
    let bullet = if ascii { "* " } else { "• " };
    let rule_width = width.saturating_sub(2).max(16);

    let mut last_category: Option<HelpCategory> = None;

    for section in sections {
        if last_category != Some(section.category) {
            if !doc.is_empty() {
                doc.push(Line::default());
            }
            let cat_banner = format!(" {} ", section.category.label().to_ascii_uppercase());
            let fill = rule_width.saturating_sub(cat_banner.len() + 2);
            let banner_str = format!(
                "{}{}{}",
                rule_char.to_string().repeat(2),
                cat_banner,
                rule_char.to_string().repeat(fill)
            );
            doc.push(Line::from(Span::styled(
                banner_str,
                theme.accent_secondary_bold_style(),
            )));
            doc.push(Line::default());
            last_category = Some(section.category);
        }

        // Anchor the section scroll offset directly on the command header!
        section_offsets.push(doc.len());

        // Command title line
        let mut title_spans = vec![Span::styled(
            format!(" {}", section.title),
            theme.accent_bold_style(),
        )];
        if !section.aliases.is_empty() {
            title_spans.push(Span::styled(
                format!("  [aliases: {}]", section.aliases.join(", ")),
                theme.muted_style(),
            ));
        }
        if let Some(badge) = &section.badge {
            title_spans.push(Span::styled(
                format!("  ({badge})"),
                theme.playing_bold_style(),
            ));
        }
        doc.push(Line::from(title_spans));
        doc.push(Line::from(Span::styled(
            format!(" {}", sub_rule_char.to_string().repeat(rule_width)),
            theme.muted_style(),
        )));

        // Description
        if !section.about.is_empty() {
            for wrapped in wrap_text(&section.about, width.saturating_sub(2)) {
                doc.push(Line::from(Span::styled(
                    format!("  {wrapped}"),
                    theme.emphasis_style(),
                )));
            }
            doc.push(Line::default());
        }

        // Usage line
        if let Some(usage) = &section.usage {
            doc.push(Line::from(Span::styled(
                "  Usage:",
                theme.warning_bold_style(),
            )));
            for wrapped in wrap_text(usage, width.saturating_sub(4)) {
                doc.push(Line::from(Span::styled(
                    format!("    {wrapped}"),
                    theme.playing_style(),
                )));
            }
            doc.push(Line::default());
        }

        // Positional arguments
        if !section.positionals.is_empty() {
            doc.push(Line::from(Span::styled(
                "  Arguments:",
                theme.warning_bold_style(),
            )));
            render_arg_list(&section.positionals, "    ", width, theme, &mut doc);
            doc.push(Line::default());
        }

        // Flags & Options
        if !section.options.is_empty() {
            let heading = if section.category == HelpCategory::Environment {
                "  Variables:"
            } else {
                "  Flags & Options:"
            };
            doc.push(Line::from(Span::styled(heading, theme.warning_bold_style())));
            render_arg_list(&section.options, "    ", width, theme, &mut doc);
            doc.push(Line::default());
        }

        // Nested subcommands (theme, plugin, daemon)
        if !section.subcommands.is_empty() {
            doc.push(Line::from(Span::styled(
                "  Subcommands:",
                theme.warning_bold_style(),
            )));
            for child in &section.subcommands {
                doc.push(Line::from(vec![
                    Span::styled(format!("    {}", child.full_name), theme.accent_bold_style()),
                    Span::styled(
                        if child.about.is_empty() {
                            String::new()
                        } else {
                            format!(" — {}", child.about)
                        },
                        theme.secondary_style(),
                    ),
                ]));
                for wrapped in wrap_text(&format!("Usage: {}", child.usage), width.saturating_sub(6))
                {
                    doc.push(Line::from(Span::styled(
                        format!("      {wrapped}"),
                        theme.playing_style(),
                    )));
                }
                if !child.positionals.is_empty() {
                    render_arg_list(&child.positionals, "      ", width, theme, &mut doc);
                }
                if !child.options.is_empty() {
                    render_arg_list(&child.options, "      ", width, theme, &mut doc);
                }
                doc.push(Line::default());
            }
        }

        // Examples
        if !section.examples.is_empty() {
            doc.push(Line::from(Span::styled(
                "  Examples:",
                theme.warning_bold_style(),
            )));
            for (cmd, desc) in &section.examples {
                for wrapped in wrap_text(cmd, width.saturating_sub(6)) {
                    doc.push(Line::from(Span::styled(
                        format!("    $ {wrapped}"),
                        theme.playing_bold_style(),
                    )));
                }
                for wrapped in wrap_text(desc, width.saturating_sub(8)) {
                    doc.push(Line::from(Span::styled(
                        format!("        {wrapped}"),
                        theme.secondary_style(),
                    )));
                }
            }
            doc.push(Line::default());
        }

        // Notes
        if !section.notes.is_empty() {
            doc.push(Line::from(Span::styled(
                "  Notes:",
                theme.warning_bold_style(),
            )));
            for note in &section.notes {
                for (i, wrapped) in wrap_text(note, width.saturating_sub(6)).into_iter().enumerate()
                {
                    let prefix = if i == 0 {
                        format!("    {bullet}")
                    } else {
                        "      ".to_string()
                    };
                    doc.push(Line::from(Span::styled(
                        format!("{prefix}{wrapped}"),
                        theme.secondary_style(),
                    )));
                }
            }
            doc.push(Line::default());
        }
    }

    RenderedDoc {
        width,
        lines: doc.lines,
        plain_lines: doc.plain_lines,
        section_offsets,
    }
}

fn render_arg_list(
    args: &[HelpArgDoc],
    indent: &str,
    width: usize,
    theme: &Theme,
    doc: &mut DocLines,
) {
    let desc_indent = format!("{indent}  ");
    let desc_width = width.saturating_sub(desc_indent.len()).max(16);

    for arg in args {
        let mut header_spans = vec![Span::styled(
            format!("{indent}{}", arg.spec),
            theme.accent_style().add_modifier(Modifier::BOLD),
        )];
        if !arg.aliases.is_empty() {
            header_spans.push(Span::styled(
                format!(" [aliases: {}]", arg.aliases.join(", ")),
                theme.muted_style(),
            ));
        }
        if arg.required {
            header_spans.push(Span::styled(" [required]", theme.error_style()));
        }
        if let Some(default_val) = &arg.default_value {
            header_spans.push(Span::styled(
                format!(" [default: {default_val}]"),
                theme.playing_style(),
            ));
        }
        if !arg.possible_values.is_empty() {
            header_spans.push(Span::styled(
                format!(" [values: {}]", arg.possible_values.join(", ")),
                theme.accent_secondary_style(),
            ));
        }
        doc.push(Line::from(header_spans));

        if !arg.description.is_empty() {
            for wrapped in wrap_text(&arg.description, desc_width) {
                doc.push(Line::from(Span::styled(
                    format!("{desc_indent}{wrapped}"),
                    theme.secondary_style(),
                )));
            }
        }
    }
}

/// Word-wrap `text` to at most `max_width` display columns, preserving explicit newlines.
fn wrap_text(text: &str, max_width: usize) -> Vec<String> {
    let limit = max_width.max(12);
    let mut out = Vec::new();

    for paragraph in text.lines() {
        let trimmed = paragraph.trim_end();
        if trimmed.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        let mut current_w = 0usize;

        for word in trimmed.split_whitespace() {
            let word_w = Span::raw(word).width();
            if current.is_empty() {
                if word_w <= limit {
                    current.push_str(word);
                    current_w = word_w;
                } else {
                    push_long_token(word, limit, &mut out);
                }
            } else if current_w + 1 + word_w <= limit {
                current.push(' ');
                current.push_str(word);
                current_w += 1 + word_w;
            } else {
                out.push(std::mem::take(&mut current));
                current_w = 0;
                if word_w <= limit {
                    current.push_str(word);
                    current_w = word_w;
                } else {
                    push_long_token(word, limit, &mut out);
                }
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
    }

    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn push_long_token(token: &str, limit: usize, out: &mut Vec<String>) {
    let mut chunk = String::new();
    let mut chunk_w = 0usize;
    for ch in token.chars() {
        let mut buf = [0u8; 4];
        let ch_w = Span::raw(&*ch.encode_utf8(&mut buf)).width();
        if chunk_w + ch_w > limit && !chunk.is_empty() {
            out.push(std::mem::take(&mut chunk));
            chunk_w = 0;
        }
        chunk.push(ch);
        chunk_w += ch_w;
    }
    if !chunk.is_empty() {
        out.push(chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{PluginArgKind, PluginArgMeta};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::PathBuf;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn build_help_sections_includes_all_builtins_nested_subcommands_and_flags() {
        let sections = build_help_sections(&[]);
        let ids: Vec<&str> = sections.iter().map(|s| s.id.as_str()).collect();

        for expected in [
            "overview", "tui", "play", "pause", "resume", "stop", "next", "prev", "rewind",
            "advance", "volume", "status", "init", "add", "create", "delete", "list", "update",
            "search", "preview", "download", "theme", "plugin", "daemon", "help-tui", "version",
            "env",
        ] {
            assert!(
                ids.contains(&expected),
                "missing expected help section '{expected}'; got {ids:?}"
            );
        }

        // Hidden internal daemon command must never appear.
        assert!(!ids.contains(&"__daemon"));

        // Verify key flags and possible values are dynamically extracted from clap.
        let preview = sections.iter().find(|s| s.id == "preview").unwrap();
        let res_flag = preview
            .options
            .iter()
            .find(|opt| opt.spec.contains("--resolution"))
            .expect("missing --resolution on preview");
        assert!(res_flag.spec.contains("-r"));
        assert_eq!(res_flag.possible_values, vec!["360", "480", "720"]);
        assert_eq!(res_flag.default_value.as_deref(), Some("360"));

        let search = sections.iter().find(|s| s.id == "search").unwrap();
        assert!(search.options.iter().any(|o| o.spec.contains("-d, --download")));
        assert!(search.options.iter().any(|o| o.spec.contains("-l, --list")));

        // Nested subcommands must be populated for theme, plugin, and daemon.
        let plugin = sections.iter().find(|s| s.id == "plugin").unwrap();
        let plugin_subs: Vec<&str> = plugin
            .subcommands
            .iter()
            .map(|c| c.full_name.as_str())
            .collect();
        for sub in [
            "tunr plugin list",
            "tunr plugin install",
            "tunr plugin remove",
            "tunr plugin enable",
            "tunr plugin disable",
            "tunr plugin info",
            "tunr plugin path",
        ] {
            assert!(plugin_subs.contains(&sub), "missing {sub} in {plugin_subs:?}");
        }
    }

    #[test]
    fn build_help_sections_includes_active_plugin_commands() {
        let plugin_cmd = PluginCommandMeta {
            plugin_name: "demo-plugin".to_string(),
            plugin_path: PathBuf::from("/tmp/libdemo.so"),
            name: "hello".to_string(),
            aliases: vec!["hi".to_string()],
            about: "Greet a user from a plugin".to_string(),
            long_about: None,
            usage: None,
            pass_through_args: false,
            requires_workspace: false,
            custom_help: false,
            args: vec![PluginArgMeta {
                name: "name".to_string(),
                short: Some('n'),
                long: Some("name".to_string()),
                value_name: Some("NAME".to_string()),
                help: Some("Recipient name".to_string()),
                default_value: Some("World".to_string()),
                kind: PluginArgKind::Option,
                required: false,
                multiple: false,
            }],
        };

        let sections = build_help_sections(&[plugin_cmd]);
        let hello = sections
            .iter()
            .find(|s| s.id == "hello")
            .expect("plugin command should appear in help-tui");
        assert_eq!(hello.category, HelpCategory::Plugin);
        assert_eq!(hello.badge.as_deref(), Some("plugin: demo-plugin"));
        assert!(hello.aliases.contains(&"hi".to_string()));
        assert!(hello.options.iter().any(|o| o.spec.contains("-n, --name")));
    }

    #[test]
    fn up_and_down_arrows_scroll_and_clamp_properly() {
        let mut state = HelpAppState::with_ascii(&[], None, Theme::tunr_dark(), None, false);
        let backend = TestBackend::new(100, 28);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal.draw(|f| state.render(f)).unwrap();
        assert_eq!(state.scroll_offset(), 0);
        assert!(state.total_lines() > 100);

        // Down arrow scrolls down one line at a time
        state.handle_key(key(KeyCode::Down), true);
        state.handle_key(key(KeyCode::Down), true);
        state.handle_key(key(KeyCode::Down), true);
        assert_eq!(state.scroll_offset(), 3);

        // Up arrow scrolls back up and clamps at 0
        state.handle_key(key(KeyCode::Up), true);
        assert_eq!(state.scroll_offset(), 2);
        state.handle_key(key(KeyCode::Up), true);
        state.handle_key(key(KeyCode::Up), true);
        state.handle_key(key(KeyCode::Up), true);
        assert_eq!(state.scroll_offset(), 0);

        // End jumps to max scroll; further Down stays clamped
        state.handle_key(key(KeyCode::End), true);
        let max_pos = state.scroll_offset();
        assert!(max_pos > 50);
        state.handle_key(key(KeyCode::Down), true);
        assert_eq!(state.scroll_offset(), max_pos);

        // Home returns to 0
        state.handle_key(key(KeyCode::Home), true);
        assert_eq!(state.scroll_offset(), 0);
    }

    #[test]
    fn initial_command_jump_and_search_and_quit_work() {
        let mut state =
            HelpAppState::with_ascii(&[], Some("preview"), Theme::tunr_light(), None, true);
        let backend = TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal.draw(|f| state.render(f)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains("tunr preview"), "expected jump to preview:\n{screen}");
        assert!(screen.contains("--resolution"), "expected preview flags:\n{screen}");
        assert!(state.scroll_offset() > 0);

        // Search for `--jobs` and jump to it
        state.handle_key(key(KeyCode::Char('/')), true);
        for ch in "--jobs".chars() {
            state.handle_key(key(KeyCode::Char(ch)), true);
        }
        state.handle_key(key(KeyCode::Enter), true);
        terminal.draw(|f| state.render(f)).unwrap();
        let after_search = buffer_text(&terminal);
        assert!(
            after_search.contains("--jobs"),
            "expected search jump to --jobs:\n{after_search}"
        );

        // First Esc clears search; second Esc quits
        assert_eq!(state.handle_key(key(KeyCode::Esc), true), None);
        assert!(state.search_query.is_empty());
        assert_eq!(
            state.handle_key(key(KeyCode::Esc), true),
            Some(HelpAction::Quit)
        );
    }

    #[test]
    fn narrow_layout_renders_cleanly_without_sidebar() {
        let mut state = HelpAppState::with_ascii(&[], None, Theme::rose_pine(), None, false);
        let backend = TestBackend::new(60, 20);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal.draw(|f| state.render(f)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains("Detailed Reference"), "missing title:\n{screen}");
        assert!(!screen.contains("Commands (Tab)"), "sidebar should hide on narrow screen:\n{screen}");
    }
}
