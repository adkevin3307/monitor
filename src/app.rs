use std::borrow::Cow;
use std::collections::BTreeSet;
use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use ansi_to_tui::IntoText;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use unicode_width::UnicodeWidthChar;

use crate::cli::Cli;
use crate::escapes;
use crate::input::{LineEditor, push_history};
use crate::matcher::Matcher;
use crate::runner::{Msg, Runner, Snapshot};

const TAB_WIDTH: usize = 8;
const MOUSE_SCROLL_LINES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    User,
    Error(i32),
    Changed,
}

#[derive(PartialEq, Eq, Clone)]
struct RowsKey {
    id: usize,
    prev: Option<usize>,
    diff: bool,
    query: Option<String>,
    /// The filters, by label.
    filters: Vec<String>,
    wrap: bool,
    numbers: bool,
    width: u16,
}

pub struct Rows {
    pub lines: Vec<Line<'static>>,
    /// Visual row index of every search match, sorted.
    pub matches: Vec<usize>,
    /// Width of the widest row (for horizontal scrolling).
    pub max_width: usize,
    /// Whether each row continues the previous one (a wrapped long line).
    pub continued: Vec<bool>,
    /// The number of each row's line in the whole output, from 1: lines keep their
    /// numbers when filters hide others, as in track.
    pub line_numbers: Vec<usize>,
    /// Columns left of the text for line numbers (0 when they are off).
    pub gutter: usize,
    /// Output lines the filters leave, of how many.
    pub shown: usize,
    pub total: usize,
}

/// A mouse selection in the output, in content coordinates (row, column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (usize, usize),
    pub cursor: (usize, usize),
    pub dragged: bool,
}

impl Selection {
    /// Start and end, in reading order; both ends are inclusive.
    pub fn range(&self) -> ((usize, usize), (usize, usize)) {
        if self.anchor <= self.cursor {
            (self.anchor, self.cursor)
        } else {
            (self.cursor, self.anchor)
        }
    }

    /// Columns `[from, to)` selected on `row`, if any.
    pub fn columns(&self, row: usize) -> Option<(usize, usize)> {
        let (start, end) = self.range();
        if row < start.0 || row > end.0 {
            return None;
        }
        let from = if row == start.0 { start.1 } else { 0 };
        let to = if row == end.0 { end.1 + 1 } else { usize::MAX };
        Some((from, to))
    }
}

pub struct App {
    pub runner: Runner,
    pub command: String,
    pub interval: Duration,
    pub precise: bool,
    pub max_history: usize,
    /// Merge runs whose result equals the previous snapshot instead of storing them.
    pub skip_unchanged: bool,
    pub max_history_bytes: usize,
    /// Bytes held by stored outputs (shared outputs counted once).
    pub history_bytes: usize,
    pub errexit: bool,
    pub chgexit: bool,

    pub history: Vec<Snapshot>,
    pub running: BTreeSet<usize>,
    /// Index into `history` while in time-machine mode.
    pub selected: Option<usize>,

    pub suspended: bool,
    pub diff: bool,
    pub bell: bool,
    pub show_title: bool,
    pub wrap: bool,
    /// Line numbers left of the output (#), as in track.
    pub show_line_numbers: bool,
    pub show_help: bool,
    /// Clear and redraw the whole screen before the next frame (r: refresh).
    pub redraw: bool,
    /// Help scroll position; `help_max` is set when it is drawn.
    pub help_scroll: usize,
    pub help_max: usize,

    pub scroll_y: usize,
    pub scroll_x: usize,
    pub view_height: usize,
    pub view_width: usize,
    /// Where the history panel was drawn last frame (empty when hidden).
    pub history_area: Rect,
    /// First visible row of the history list, kept between frames.
    pub history_offset: usize,
    /// Inner area of the output panel last frame, line numbers included.
    pub output_area: Rect,
    /// Where the output text was drawn last frame (right of the line numbers).
    pub content_area: Rect,
    pub selection: Option<Selection>,
    /// Text being selected in the history list: (list row, column after the marker).
    pub history_selection: Option<Selection>,
    /// Snapshot (by id) held on screen while a selection is being made,
    /// so new output can't shift the text under the mouse.
    pinned: Option<usize>,

    /// The active search; `search_hidden` hides its highlights (esc, like vim's
    /// :noh) until n / N.
    pub search: Option<Matcher>,
    pub search_hidden: bool,
    /// The search box is open (`/`); `editor` holds what is typed.
    pub search_open: bool,
    pub editor: LineEditor,
    search_history: Vec<String>,
    /// Scroll position when the search box opened, restored on cancel.
    search_origin: usize,
    /// Line filters (`&`), like track's: only lines that pass all of them are shown.
    pub filters: Vec<Matcher>,
    /// The filter box is open (`&`); `editor` holds what is typed.
    pub filter_open: bool,
    filter_history: Vec<String>,
    /// The go-to-line box is open (`:`); `editor` holds what is typed.
    pub goto_open: bool,
    pub message: Option<String>,
    /// A line to go to (`:`), once the rows for the frame are built.
    pending_line: Option<usize>,
    /// A jump to a search match, done once the rows for the frame are built.
    pending_jump: Option<Jump>,
    /// Row of the current search match: highlighted, and where n / N continue from
    /// while it is on screen (like git-graph's selected commit).
    current_match: Option<usize>,

    pub exit: Option<ExitReason>,
    cache: Option<(RowsKey, Rows)>,
    /// What changed from the previous snapshot, keyed by (snapshot id, previous id).
    change_cache: Option<((usize, usize), Option<Change>)>,
}

/// Lines that differ from the previous snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    /// First differing line (1-based).
    pub first: usize,
    pub lines: usize,
}

/// The output as it is shown: only its color sequences (see `escapes`), and of each
/// line only the text after its last carriage return (progress bars and spinners write
/// over the line), the same as in track.
pub fn clean_output(output: &str) -> Cow<'_, str> {
    let colors = escapes::keep_colors(output);
    if !colors.contains('\r') {
        return colors;
    }
    let lines: Vec<&str> = colors.split('\n').map(after_last_cr).collect();
    Cow::Owned(lines.join("\n"))
}

fn after_last_cr(line: &str) -> &str {
    let line = line.strip_suffix('\r').unwrap_or(line);
    match line.contains('\r') {
        true => line.rsplit('\r').find(|seg| !seg.is_empty()).unwrap_or(""),
        false => line,
    }
}

/// Compares two outputs line by line, as they are shown.
pub fn line_change(prev: &str, cur: &str) -> Option<Change> {
    let (prev, cur) = (clean_output(prev), clean_output(cur));
    let (mut a, mut b) = (prev.lines(), cur.lines());
    let mut first = None;
    let mut lines = 0;
    for i in 1.. {
        match (a.next(), b.next()) {
            (None, None) => break,
            (x, y) if x == y => {}
            _ => {
                first.get_or_insert(i);
                lines += 1;
            }
        }
    }
    first.map(|first| Change { first, lines })
}

impl App {
    pub fn new(cli: &Cli, runner: Runner) -> Self {
        App {
            runner,
            command: cli.command_display(),
            interval: cli.interval,
            precise: cli.precise,
            max_history: cli.max_history as usize,
            skip_unchanged: !cli.keep_unchanged,
            max_history_bytes: cli.max_history_size,
            history_bytes: 0,
            errexit: cli.errexit,
            chgexit: cli.chgexit,
            history: Vec::new(),
            running: BTreeSet::new(),
            selected: None,
            suspended: false,
            diff: cli.differences,
            bell: cli.bell,
            show_title: !cli.no_title,
            wrap: cli.wrap,
            show_line_numbers: cli.line_numbers,
            show_help: false,
            redraw: false,
            help_scroll: 0,
            help_max: 0,
            scroll_y: 0,
            scroll_x: 0,
            view_height: 0,
            view_width: 0,
            history_area: Rect::default(),
            history_offset: 0,
            output_area: Rect::default(),
            content_area: Rect::default(),
            selection: None,
            history_selection: None,
            pinned: None,
            search: None,
            search_hidden: false,
            search_open: false,
            editor: LineEditor::default(),
            search_history: Vec::new(),
            search_origin: 0,
            filters: Vec::new(),
            filter_open: false,
            filter_history: Vec::new(),
            goto_open: false,
            message: None,
            pending_line: None,
            pending_jump: None,
            current_match: None,
            exit: None,
            cache: None,
            change_cache: None,
        }
    }

    pub fn time_machine(&self) -> bool {
        self.selected.is_some()
    }

    /// An input box is open: search (`/`), filter (`&`) or go to line (`:`).
    fn input_open(&self) -> bool {
        self.search_open || self.filter_open || self.goto_open
    }

    pub fn current_index(&self) -> Option<usize> {
        if let Some(i) = self.selected {
            return Some(i);
        }
        if let Some(id) = self.pinned
            && let Ok(i) = self.history.binary_search_by_key(&id, |s| s.id)
        {
            return Some(i);
        }
        self.history.len().checked_sub(1)
    }

    pub fn current(&self) -> Option<&Snapshot> {
        self.current_index().map(|i| &self.history[i])
    }

    // ---------------------------------------------------------------- runner

    pub fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Started(id) => {
                self.running.insert(id);
            }
            Msg::Finished(mut snap) => {
                self.running.remove(&snap.id);
                // Ordered by the newest run each snapshot stands for, so a run that
                // finishes late can't pass one that already includes a newer run.
                let pos = self.history.partition_point(|s| s.last_id < snap.id);
                let is_latest = pos == self.history.len();
                let failed = snap.code != Some(0);
                let code = snap.code.unwrap_or(-1);
                if is_latest && failed && self.errexit {
                    self.exit = Some(ExitReason::Error(code));
                }

                if self.skip_unchanged
                    && let Some(prev) = pos.checked_sub(1).map(|p| &mut self.history[p])
                    && prev.same_result(&snap)
                {
                    prev.absorb(&snap);
                    return;
                }

                snap.changed = match pos.checked_sub(1) {
                    Some(p) => {
                        let prev = &self.history[p].output;
                        if **prev == *snap.output {
                            // Unchanged: share the previous buffer instead of keeping a copy.
                            snap.output = prev.clone();
                            false
                        } else {
                            true
                        }
                    }
                    None => false,
                };
                if let Some(next) = self.history.get_mut(pos) {
                    if *next.output == *snap.output {
                        next.output = snap.output.clone();
                        next.changed = false;
                    } else {
                        next.changed = true;
                    }
                }
                let changed = snap.changed;
                self.history.insert(pos, snap);
                if let Some(sel) = self.selected.as_mut()
                    && pos <= *sel
                {
                    *sel += 1;
                }
                // With precise mode, runs can finish out of order: the newer
                // neighbour may now turn out to be an unchanged repeat.
                if self.skip_unchanged
                    && self
                        .history
                        .get(pos + 1)
                        .is_some_and(|n| n.same_result(&self.history[pos]))
                {
                    let next = self.history.remove(pos + 1);
                    self.history[pos].absorb(&next);
                    if let Some(sel) = self.selected.as_mut()
                        && *sel > pos
                    {
                        *sel -= 1;
                    }
                    if pos + 1 < self.history.len() {
                        let differs = *self.history[pos + 1].output != *self.history[pos].output;
                        self.history[pos + 1].changed = differs;
                    }
                }
                self.trim_history();

                if is_latest && changed {
                    if self.bell {
                        let mut out = std::io::stdout();
                        let _ = out.write_all(b"\x07");
                        let _ = out.flush();
                    }
                    if self.chgexit {
                        self.exit = Some(ExitReason::Changed);
                    }
                }
            }
        }
    }

    /// Bytes owned by `history[i]`, i.e. not shared with the snapshot before it.
    fn owned_bytes(&self, i: usize) -> usize {
        let out = &self.history[i].output;
        match i.checked_sub(1) {
            Some(p) if Arc::ptr_eq(&self.history[p].output, out) => 0,
            _ => out.len(),
        }
    }

    /// Drops the oldest snapshots until both the count and the byte budget
    /// are respected (the newest snapshot is always kept).
    fn trim_history(&mut self) {
        let mut total: usize = (0..self.history.len()).map(|i| self.owned_bytes(i)).sum();
        let mut excess = 0;
        while self.history.len() - excess > 1
            && (self.history.len() - excess > self.max_history || total > self.max_history_bytes)
        {
            let first = &self.history[excess].output;
            let shared = self
                .history
                .get(excess + 1)
                .is_some_and(|n| Arc::ptr_eq(&n.output, first));
            if !shared {
                total -= first.len();
            }
            excess += 1;
        }
        self.history_bytes = total;
        if excess == 0 {
            return;
        }
        self.history.drain(..excess);
        if let Some(sel) = self.selected.as_mut() {
            *sel = sel.saturating_sub(excess);
        }
    }

    // ------------------------------------------------------------- rendering

    /// Rows of the currently displayed snapshot, laid out for `width` columns.
    pub fn rows(&mut self, width: u16) -> Option<&Rows> {
        let idx = self.current_index()?;
        let key = RowsKey {
            id: self.history[idx].id,
            prev: idx.checked_sub(1).map(|p| self.history[p].id),
            diff: self.diff,
            query: self.highlight_query(),
            filters: self.filters.iter().map(Matcher::label).collect(),
            wrap: self.wrap,
            numbers: self.show_line_numbers,
            width,
        };
        if self.cache.as_ref().map(|(k, _)| k) != Some(&key) {
            let prev = if self.diff {
                idx.checked_sub(1).map(|p| &self.history[p])
            } else {
                None
            };
            let matcher = key.query.as_deref().and_then(|q| Matcher::new(q, false));
            let rows = build_rows(
                &self.history[idx],
                prev,
                matcher.as_ref(),
                &self.filters,
                self.wrap,
                self.show_line_numbers,
                width as usize,
            );
            self.cache = Some((key, rows));
        }
        self.cache.as_ref().map(|(_, r)| r)
    }

    /// What the shown snapshot changed from the one before it (cached).
    pub fn change(&mut self) -> Option<Change> {
        let idx = self.current_index()?;
        let prev = idx.checked_sub(1)?;
        let key = (self.history[idx].id, self.history[prev].id);
        if self.change_cache.as_ref().map(|(k, _)| k) != Some(&key) {
            let change = line_change(&self.history[prev].output, &self.history[idx].output);
            self.change_cache = Some((key, change));
        }
        self.change_cache.as_ref().and_then(|(_, c)| *c)
    }

    /// Text of history list row `row` (newest first), after the selection marker.
    pub fn history_row_text(&self, row: usize) -> Option<String> {
        let s = &self.history[self.history.len().checked_sub(row + 1)?];
        let runs = if s.runs > 1 {
            format!(" ×{}", s.runs)
        } else {
            String::new()
        };
        Some(format!("{}{runs}", s.start.format("%H:%M:%S")))
    }

    /// Rows built by the last call to [`App::rows`].
    pub fn cached_rows(&self) -> Option<&Rows> {
        self.cache.as_ref().map(|(_, r)| r)
    }

    fn row_count(&self) -> usize {
        self.cache.as_ref().map(|(_, r)| r.lines.len()).unwrap_or(0)
    }

    pub fn clamp_scroll(&mut self) {
        let max_y = self.row_count().saturating_sub(self.view_height);
        self.scroll_y = self.scroll_y.min(max_y);
        if self.wrap {
            self.scroll_x = 0;
        } else {
            let w = self.cache.as_ref().map(|(_, r)| r.max_width).unwrap_or(0);
            self.scroll_x = self.scroll_x.min(w.saturating_sub(self.view_width));
        }
    }

    // ----------------------------------------------------------------- input

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // ctrl-c cancels an input box (like esc) and quits anywhere else, as in track
        // and git-graph.
        if ctrl && key.code == KeyCode::Char('c') && !self.input_open() {
            self.exit = Some(ExitReason::User);
            return;
        }

        if self.search_open {
            self.on_search_key(key, ctrl);
            return;
        }
        if self.filter_open {
            self.on_filter_key(key, ctrl);
            return;
        }
        if self.goto_open {
            self.on_goto_key(key, ctrl);
            return;
        }

        if self.show_help {
            // Scroll when the help doesn't fit; any other key closes it.
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => self.help_scroll += 1,
                KeyCode::Char('k') | KeyCode::Up => {
                    self.help_scroll = self.help_scroll.saturating_sub(1)
                }
                KeyCode::PageDown => self.help_scroll += 10,
                KeyCode::PageUp => self.help_scroll = self.help_scroll.saturating_sub(10),
                KeyCode::Char('g') => self.help_scroll = 0,
                KeyCode::Char('G') => self.help_scroll = usize::MAX,
                _ => self.show_help = false,
            }
            self.help_scroll = self.help_scroll.min(self.help_max);
            return;
        }
        self.selection = None;
        self.history_selection = None;
        self.pinned = None;

        self.message = None;
        let half = (self.view_height / 2).max(1);
        let page = self.view_height.max(1);

        // Ctrl or alt with a character does only its own binding, never the plain key's
        // action, as in track: ctrl-q doesn't quit, alt-w doesn't wrap. (Ctrl and alt
        // together are AltGr on some keyboards, which types ordinary characters.)
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        if let KeyCode::Char(c) = key.code
            && ctrl != alt
            && !(ctrl && matches!(c, 'd' | 'u' | 'f' | 'b'))
        {
            return;
        }
        match key.code {
            // Ctrl scrolling first so the plain-letter toggles below don't shadow it.
            KeyCode::Char('d') if ctrl => self.scroll_y += half,
            KeyCode::Char('u') if ctrl => self.scroll_y = self.scroll_y.saturating_sub(half),
            KeyCode::Char('f') if ctrl => self.scroll_y += page,
            KeyCode::Char('b') if ctrl => self.scroll_y = self.scroll_y.saturating_sub(page),

            KeyCode::Char('q') => self.exit = Some(ExitReason::User),
            KeyCode::Esc => {
                // First hide the search highlights (n / N show them again), then go
                // back to the live view, then remove the newest filter.
                if self.search.is_some() && !self.search_hidden {
                    self.search_hidden = true;
                } else if self.time_machine() {
                    self.selected = None;
                } else if let Some(removed) = self.filters.pop() {
                    self.message = Some(format!("Filter removed: {}", removed.label()));
                }
            }
            KeyCode::Char('?') => {
                self.show_help = true;
                self.help_scroll = 0;
            }

            // time machine
            KeyCode::Char(' ') => {
                self.selected = match self.selected {
                    Some(_) => None,
                    None => self.history.len().checked_sub(1),
                };
            }
            KeyCode::Char('J') => self.move_history(-1),
            KeyCode::Char('K') => self.move_history(1),
            KeyCode::Char('<') => self.jump_history(0),
            KeyCode::Char('>') => self.jump_history(usize::MAX),

            // toggles
            KeyCode::Char('s') => {
                self.suspended = !self.suspended;
                self.runner.set_suspended(self.suspended);
            }
            // Refresh: run the command now and redraw the whole screen, like r
            // in track and git-graph.
            KeyCode::Char('r') => {
                self.runner.run_now();
                self.redraw = true;
                self.message = Some("Refreshed".into());
            }
            KeyCode::Char('d') => self.diff = !self.diff,
            KeyCode::Char('b') => {
                self.bell = !self.bell;
                self.message = Some(format!("Bell {}", if self.bell { "on" } else { "off" }));
            }
            KeyCode::Char('t') => self.show_title = !self.show_title,
            KeyCode::Char('w') => self.wrap = !self.wrap,
            KeyCode::Char('#') => self.show_line_numbers = !self.show_line_numbers,

            // scrolling
            KeyCode::Char('j') | KeyCode::Down => self.scroll_y += 1,
            KeyCode::Char('k') | KeyCode::Up => self.scroll_y = self.scroll_y.saturating_sub(1),
            KeyCode::PageDown => self.scroll_y += page,
            KeyCode::PageUp => self.scroll_y = self.scroll_y.saturating_sub(page),
            KeyCode::Char('g') => self.scroll_y = 0,
            KeyCode::Char('G') => self.scroll_y = usize::MAX,
            KeyCode::Char('h') | KeyCode::Left => self.scroll_x = self.scroll_x.saturating_sub(4),
            KeyCode::Char('l') | KeyCode::Right => self.scroll_x += 4,
            // Line start / end (clamp_scroll stops at the end of the widest line)
            KeyCode::Char('H') => {
                self.scroll_x = self.scroll_x.saturating_sub((self.view_width / 2).max(1))
            }
            KeyCode::Char('L') => self.scroll_x += (self.view_width / 2).max(1),
            KeyCode::Home => self.scroll_x = 0,
            KeyCode::End => self.scroll_x = usize::MAX,
            // Go to a line number, as in track
            KeyCode::Char(':') => {
                self.goto_open = true;
                self.editor.clear();
            }

            // search
            KeyCode::Char('/') => {
                self.search_open = true;
                self.editor.clear();
                self.search_origin = self.scroll_y;
            }
            KeyCode::Char('n') => self.request_jump(Jump::Next),
            KeyCode::Char('N') => self.request_jump(Jump::Prev),
            // filter
            KeyCode::Char('&') => {
                self.filter_open = true;
                self.editor.clear();
            }
            _ => {}
        }
        self.clamp_scroll();
    }

    pub fn on_mouse(&mut self, mouse: MouseEvent) {
        // ctrl + wheel scrolls faster, as in track and git-graph.
        let lines = if mouse.modifiers.contains(KeyModifiers::CONTROL) {
            15
        } else {
            MOUSE_SCROLL_LINES
        };
        if self.show_help {
            match mouse.kind {
                MouseEventKind::ScrollDown => {
                    self.help_scroll = (self.help_scroll + 3).min(self.help_max)
                }
                MouseEventKind::ScrollUp => self.help_scroll = self.help_scroll.saturating_sub(3),
                _ => {}
            }
            return;
        }
        if self.input_open() {
            return;
        }
        let pos = Position::new(mouse.column, mouse.row);
        let over_history = self.history_area.contains(pos);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if self.output_area.contains(pos) => {
                let at = self.content_pos(mouse.column, mouse.row);
                self.selection = Some(Selection {
                    anchor: at,
                    cursor: at,
                    dragged: false,
                });
                self.pinned = self.current().map(|s| s.id);
                return;
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selection.is_some() => {
                // Dragging past the top or bottom edge scrolls the output.
                if mouse.row < self.output_area.y {
                    self.scroll_y = self.scroll_y.saturating_sub(1);
                } else if mouse.row >= self.output_area.bottom() {
                    self.scroll_y += 1;
                }
                self.clamp_scroll();
                let at = self.content_pos(mouse.column, mouse.row);
                if let Some(sel) = self.selection.as_mut() {
                    sel.cursor = at;
                    sel.dragged = true;
                }
                return;
            }
            MouseEventKind::Up(MouseButton::Left) if self.selection.is_some() => {
                self.finish_selection();
                return;
            }
            // In the history, a click picks a result and a drag selects text.
            MouseEventKind::Down(MouseButton::Left) if over_history => {
                self.click_history(mouse.row);
                self.message = None;
                if let Some(at) = self.history_pos(mouse.column, mouse.row) {
                    self.history_selection = Some(Selection {
                        anchor: at,
                        cursor: at,
                        dragged: false,
                    });
                }
                return;
            }
            MouseEventKind::Drag(MouseButton::Left) if self.history_selection.is_some() => {
                let at = self.history_pos(mouse.column, mouse.row);
                if let (Some(sel), Some(at)) = (self.history_selection.as_mut(), at) {
                    sel.cursor = at;
                    sel.dragged = true;
                }
                return;
            }
            MouseEventKind::Up(MouseButton::Left) if self.history_selection.is_some() => {
                if let Some(sel) = self.history_selection.take().filter(|s| s.dragged) {
                    let text = self.history_text(&sel);
                    self.copy_text(&text);
                }
                return;
            }
            // The history lists newest first, so scrolling down goes to older results.
            MouseEventKind::ScrollDown if over_history => self.move_history(-1),
            MouseEventKind::ScrollUp if over_history => self.move_history(1),
            MouseEventKind::ScrollDown => self.scroll_y += lines,
            MouseEventKind::ScrollUp => self.scroll_y = self.scroll_y.saturating_sub(lines),
            MouseEventKind::ScrollRight => self.scroll_x += 4,
            MouseEventKind::ScrollLeft => self.scroll_x = self.scroll_x.saturating_sub(4),
            _ => return,
        }
        self.clamp_scroll();
    }

    /// Maps a terminal cell to (row, column) in the output content, clamped to the
    /// visible output text (a cell over the line numbers gives the first column shown).
    fn content_pos(&self, x: u16, y: u16) -> (usize, usize) {
        let a = self.content_area;
        // `.max`: an area shrunk to nothing mid-drag must not make min > max
        let x = x.clamp(a.x, a.right().saturating_sub(1).max(a.x));
        let y = y.clamp(a.y, a.bottom().saturating_sub(1).max(a.y));
        let rows = self.cached_rows().map(|r| r.lines.len()).unwrap_or(0);
        let row = (self.scroll_y + (y - a.y) as usize).min(rows.saturating_sub(1));
        (row, self.scroll_x + (x - a.x) as usize)
    }

    /// Copies the selected text to the clipboard and releases the view.
    fn finish_selection(&mut self) {
        let sel = self.selection.take();
        self.pinned = None;
        let Some(sel) = sel.filter(|s| s.dragged) else {
            return;
        };
        let Some(rows) = self.cached_rows() else {
            return;
        };
        let text = selected_text(rows, &sel);
        self.copy_text(&text);
    }

    /// Copies `text` (if any) to the clipboard and says so in the footer.
    fn copy_text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.message = Some(crate::terminal::copy(&mut std::io::stdout(), text));
    }

    /// The history text covered by `sel`, one list row per line.
    pub fn history_text(&self, sel: &Selection) -> String {
        let (start, end) = sel.range();
        let lines: Vec<String> = (start.0..=end.0)
            .filter_map(|r| {
                let (from, to) = sel.columns(r)?;
                Some(slice_columns(&self.history_row_text(r)?, from, to))
            })
            .collect();
        lines.join("\n")
    }

    /// Maps a terminal cell to (row, column) in the history list text, clamped to
    /// the list; the column skips the 2-cell selection marker.
    fn history_pos(&self, x: u16, y: u16) -> Option<(usize, usize)> {
        let inner = self.history_area.inner(Margin {
            vertical: 1,
            horizontal: 1,
        });
        if inner.width == 0 || inner.height == 0 || self.history.is_empty() {
            return None;
        }
        let x = x.clamp(inner.x, inner.right() - 1);
        let y = y.clamp(inner.y, inner.bottom() - 1);
        let row = (self.history_offset + (y - inner.y) as usize).min(self.history.len() - 1);
        Some((row, ((x - inner.x) as usize).saturating_sub(2)))
    }

    /// Selects the history row at terminal row `y` (clicks on the border are ignored).
    fn click_history(&mut self, y: u16) {
        let inner = self.history_area.inner(Margin {
            vertical: 1,
            horizontal: 1,
        });
        if y < inner.y || y >= inner.bottom() {
            return;
        }
        // The list shows the newest result first.
        let row = self.history_offset + (y - inner.y) as usize;
        if let Some(idx) = self.history.len().checked_sub(row + 1) {
            self.selected = Some(idx);
        }
    }

    /// `delta` > 0 moves to newer snapshots, < 0 to older ones.
    fn move_history(&mut self, delta: isize) {
        let Some(cur) = self.current_index() else {
            return;
        };
        let last = self.history.len() - 1;
        let next = cur.saturating_add_signed(delta).min(last);
        self.selected = Some(next);
    }

    fn jump_history(&mut self, idx: usize) {
        if let Some(last) = self.history.len().checked_sub(1) {
            self.selected = Some(idx.min(last));
        }
    }

    /// The pattern to highlight: what is being typed in the search box, or the
    /// active search unless its highlights are hidden.
    fn highlight_query(&self) -> Option<String> {
        if self.search_open {
            Some(self.editor.text().to_string()).filter(|q| !q.is_empty())
        } else {
            self.search
                .as_ref()
                .filter(|_| !self.search_hidden)
                .map(|m| m.pattern.clone())
        }
    }

    /// Keys while the search box is open.
    fn on_search_key(&mut self, key: KeyEvent, ctrl: bool) {
        let before = self.editor.text().to_string();
        match key.code {
            KeyCode::Char('c') if ctrl => {
                self.search_open = false;
                self.scroll_y = self.search_origin;
                return;
            }
            KeyCode::Esc => {
                // Cancel: back to where the search started, with the old search.
                self.search_open = false;
                self.scroll_y = self.search_origin;
                return;
            }
            KeyCode::Enter => {
                let text = self.editor.text().to_string();
                let query = if text.trim().is_empty() {
                    String::new()
                } else {
                    text
                };
                push_history(&mut self.search_history, &query);
                self.search = Matcher::new(&query, false);
                self.search_hidden = false;
                self.search_open = false;
                self.current_match = None;
                self.scroll_y = self.search_origin;
                if self.search.is_some() {
                    self.pending_jump = Some(Jump::From(self.search_origin, true));
                }
                return;
            }
            KeyCode::Backspace if self.editor.text().is_empty() => {
                self.search_open = false;
                self.scroll_y = self.search_origin;
                return;
            }
            KeyCode::Up => self.editor.history_prev(&self.search_history),
            KeyCode::Down => self.editor.history_next(&self.search_history),
            _ => edit_input(&mut self.editor, key, ctrl),
        }
        // Search while typing: jump to the first match from where it started.
        if self.editor.text() != before {
            self.scroll_y = self.search_origin;
            self.pending_jump = Some(Jump::From(self.search_origin, false));
        }
    }

    /// Keys while the filter box is open, as in track: enter adds the filter (filters
    /// stack, and `!pattern` hides matching lines), and an empty enter removes them all.
    fn on_filter_key(&mut self, key: KeyEvent, ctrl: bool) {
        match key.code {
            KeyCode::Esc => self.filter_open = false,
            KeyCode::Char('c') if ctrl => self.filter_open = false,
            KeyCode::Backspace if self.editor.text().is_empty() => self.filter_open = false,
            KeyCode::Enter => {
                // Spaces are significant in patterns; an all-blank pattern counts as empty
                let text = self.editor.text();
                let query = if text.trim().is_empty() {
                    String::new()
                } else {
                    text.to_string()
                };
                self.filter_open = false;
                match Matcher::new(&query, true) {
                    Some(filter) => {
                        push_history(&mut self.filter_history, &query);
                        self.filters.push(filter);
                    }
                    None if query.is_empty() => {
                        if !self.filters.is_empty() {
                            self.filters.clear();
                            self.message = Some("All filters cleared".into());
                        }
                    }
                    // A lone `!` has nothing to hide
                    None => self.message = Some("Empty pattern".into()),
                }
                // The rows change: n / N start from the screen
                self.current_match = None;
            }
            KeyCode::Up => self.editor.history_prev(&self.filter_history),
            KeyCode::Down => self.editor.history_next(&self.filter_history),
            _ => edit_input(&mut self.editor, key, ctrl),
        }
    }

    /// Keys while the go-to-line box is open, as in track: enter goes to the line once
    /// the rows for the next frame are built.
    fn on_goto_key(&mut self, key: KeyEvent, ctrl: bool) {
        match key.code {
            KeyCode::Esc => self.goto_open = false,
            KeyCode::Char('c') if ctrl => self.goto_open = false,
            KeyCode::Backspace if self.editor.text().is_empty() => self.goto_open = false,
            KeyCode::Enter => {
                self.goto_open = false;
                let text = self.editor.text().trim();
                match text.parse::<usize>() {
                    Ok(n) if n > 0 => self.pending_line = Some(n),
                    _ if text.is_empty() => {}
                    _ => self.message = Some(format!("Invalid line number: {text}")),
                }
            }
            _ => edit_input(&mut self.editor, key, ctrl),
        }
    }

    /// Puts line `n` of the output (numbered from 1, as `#` shows) in the middle of the
    /// view, like track's `:`. For a line the filters hide, the next line shown.
    fn goto_line(&mut self, n: usize) {
        let Some(rows) = self.cached_rows() else {
            return;
        };
        let (total, last_row) = (rows.total, rows.lines.len().saturating_sub(1));
        let row = rows.line_numbers.partition_point(|&l| l < n);
        let shown = rows.line_numbers.get(row) == Some(&n);
        if n > total {
            self.message = Some(format!("Line {n} is past the end (last is {total})"));
            return;
        }
        if !shown {
            self.message = Some(format!("Line {n} is hidden by the filter"));
        }
        self.scroll_y = row.min(last_row).saturating_sub(self.view_height / 2);
    }

    /// n / N: shows hidden highlights and jumps once the rows are rebuilt.
    fn request_jump(&mut self, jump: Jump) {
        if self.search.is_none() {
            self.message = Some("No active search (press / to search)".into());
            return;
        }
        self.search_hidden = false;
        self.pending_jump = Some(jump);
    }

    fn do_jump(&mut self, jump: Jump) {
        let Some((_, rows)) = self.cache.as_ref() else {
            return;
        };
        let n = rows.matches.len();
        if n == 0 {
            if !matches!(jump, Jump::From(_, false)) {
                let label = self.search.as_ref().map(Matcher::label).unwrap_or_default();
                self.message = Some(format!("Pattern not found: {label}"));
            }
            return;
        }
        let matches = &rows.matches;
        let (top, bottom) = (self.scroll_y, self.scroll_y + self.view_height);
        let (target, wrapped) = match (jump, self.match_cursor()) {
            (Jump::From(from, _), _) => match matches.iter().position(|&r| r >= from) {
                Some(i) => (i, None),
                None => (0, None),
            },
            // From the current match while it is on screen, else from the screen
            (Jump::Next, Some(i)) if i + 1 < n => (i + 1, None),
            (Jump::Next, Some(_)) => (0, Some(true)),
            (Jump::Next, None) => match matches.iter().position(|&r| r >= top) {
                Some(i) => (i, None),
                None => (0, Some(true)),
            },
            (Jump::Prev, Some(i)) if i > 0 => (i - 1, None),
            (Jump::Prev, Some(_)) => (n - 1, Some(false)),
            (Jump::Prev, None) => match matches.iter().rposition(|&r| r < bottom) {
                Some(i) => (i, None),
                None => (n - 1, Some(false)),
            },
        };
        match wrapped {
            Some(true) => self.message = Some("Search hit BOTTOM, continuing at TOP".into()),
            Some(false) => self.message = Some("Search hit TOP, continuing at BOTTOM".into()),
            None => {}
        }
        let row = matches[target];
        self.current_match = Some(row);
        self.reveal_row(row);
    }

    /// Scrolls only as far as needed to show `row` with a few rows of context, the
    /// way git-graph keeps its selected commit in view.
    fn reveal_row(&mut self, row: usize) {
        let margin = 3.min(self.view_height / 4);
        if row < self.scroll_y + margin {
            self.scroll_y = row.saturating_sub(margin);
        } else if row + margin >= self.scroll_y + self.view_height {
            self.scroll_y = (row + margin + 1).saturating_sub(self.view_height);
        }
    }

    /// Index (into the matches) of the current match, while it is on screen.
    pub fn match_cursor(&self) -> Option<usize> {
        let row = self.current_match?;
        if row < self.scroll_y || row >= self.scroll_y + self.view_height {
            return None;
        }
        self.cached_rows()?.matches.binary_search(&row).ok()
    }

    /// Row of the current match, highlighted unless esc has hidden the highlights.
    pub fn current_match_row(&self) -> Option<usize> {
        self.match_cursor()
            .filter(|_| !self.search_hidden && !self.search_open)
            .and(self.current_match)
    }

    /// The current match's position (while on screen) and how many there are.
    pub fn match_position(&self) -> (Option<usize>, usize) {
        let total = self.cached_rows().map_or(0, |r| r.matches.len());
        (self.match_cursor(), total)
    }

    /// Called after rows are (re)built for the frame: performs a deferred jump to a
    /// line or a search match once the rows and match positions are known.
    pub fn after_layout(&mut self) {
        if let Some(n) = self.pending_line.take() {
            self.goto_line(n);
        }
        if let Some(jump) = self.pending_jump.take() {
            self.do_jump(jump);
        }
        self.clamp_scroll();
    }
}

/// Editing keys shared by the search, filter and go-to-line boxes, the same as in
/// track's and git-graph's input boxes.
fn edit_input(editor: &mut LineEditor, key: KeyEvent, ctrl: bool) {
    match key.code {
        KeyCode::Backspace => editor.backspace(),
        KeyCode::Delete => editor.delete(),
        KeyCode::Left => editor.left(),
        KeyCode::Right => editor.right(),
        KeyCode::Home => editor.home(),
        KeyCode::End => editor.end(),
        KeyCode::Char('a') if ctrl => editor.home(),
        KeyCode::Char('e') if ctrl => editor.end(),
        KeyCode::Char('u') if ctrl => editor.kill_to_start(),
        KeyCode::Char('w') if ctrl => editor.delete_word(),
        KeyCode::Char(c) if !ctrl => editor.insert(c),
        _ => {}
    }
}

#[derive(Debug, Clone, Copy)]
enum Jump {
    /// The first match at or after a row (wrapping); `true` reports "not found".
    From(usize, bool),
    Next,
    Prev,
}

/// Turns a snapshot into display rows: parses ANSI colors, expands tabs, leaves out
/// the lines `filters` hide, highlights differences from `prev` and matches of `search`,
/// and wraps. Filters and the search match the text as shown, like track's. With
/// `numbers`, line numbers take the left of `width`.
pub fn build_rows(
    snap: &Snapshot,
    prev: Option<&Snapshot>,
    search: Option<&Matcher>,
    filters: &[Matcher],
    wrap: bool,
    numbers: bool,
    width: usize,
) -> Rows {
    let lines = styled_chars(&snap.output);
    let prev_lines: Option<Vec<Vec<char>>> = prev.map(|p| {
        styled_chars(&p.output)
            .into_iter()
            .map(|l| l.into_iter().map(|(c, _)| c).collect())
            .collect()
    });

    let diff_style = Style::default().add_modifier(Modifier::REVERSED);
    let match_style = Style::default().bg(Color::Yellow).fg(Color::Black);

    let mut rows = Vec::new();
    let mut continued = Vec::new();
    let mut line_numbers = Vec::new();
    let mut matches = Vec::new();
    let mut max_width = 0;
    let total = lines.len();
    // As wide as the last line's number (at least 3 digits), then " │ ", as in track
    let gutter = if numbers {
        total.max(1).to_string().len().max(3) + 3
    } else {
        0
    };
    let width = width.saturating_sub(gutter).max(1);
    let mut shown = 0;

    for (i, mut line) in lines.into_iter().enumerate() {
        let hay: String = if search.is_some() || !filters.is_empty() {
            line.iter().map(|(c, _)| *c).collect()
        } else {
            String::new()
        };
        if !filters.iter().all(|f| f.is_match(&hay)) {
            continue;
        }
        shown += 1;
        // Differences are by line number in the whole output, shown or not
        if let Some(prev_lines) = &prev_lines {
            let empty = Vec::new();
            let old = prev_lines.get(i).unwrap_or(&empty);
            for (j, (c, style)) in line.iter_mut().enumerate() {
                if old.get(j) != Some(c) {
                    *style = style.patch(diff_style);
                }
            }
        }

        let mut match_starts = Vec::new();
        if let Some(search) = search {
            // Regex byte ranges mapped back to character indices.
            let char_at: Vec<usize> = hay.char_indices().map(|(b, _)| b).collect();
            let index = |byte: usize| char_at.partition_point(|&b| b < byte);
            for range in search.find_ranges(&hay) {
                let (start, end) = (index(range.start), index(range.end));
                match_starts.push(start);
                for cell in &mut line[start..end] {
                    cell.1 = cell.1.patch(match_style);
                }
            }
        }

        // Lay out into visual rows.
        let mut row: Vec<(char, Style)> = Vec::new();
        let mut row_w = 0;
        let mut cont = false;
        let mut starts = match_starts.into_iter().peekable();
        for (j, (c, style)) in line.into_iter().enumerate() {
            let cw = c.width().unwrap_or(0);
            if wrap && row_w + cw > width && !row.is_empty() {
                max_width = max_width.max(row_w);
                rows.push(to_line(std::mem::take(&mut row)));
                continued.push(cont);
                line_numbers.push(i + 1);
                cont = true;
                row_w = 0;
            }
            while starts.peek() == Some(&j) {
                starts.next();
                matches.push(rows.len());
            }
            row.push((c, style));
            row_w += cw;
        }
        max_width = max_width.max(row_w);
        rows.push(to_line(row));
        continued.push(cont);
        line_numbers.push(i + 1);
    }
    matches.dedup();

    Rows {
        lines: rows,
        matches,
        max_width,
        continued,
        line_numbers,
        gutter,
        shown,
        total,
    }
}

/// Parses ANSI output into lines of (char, style), expanding tabs and
/// dropping other control characters.
fn styled_chars(output: &str) -> Vec<Vec<(char, Style)>> {
    let output = clean_output(output);
    let output = output.strip_suffix('\n').unwrap_or(&output);
    let text: Text = output
        .as_bytes()
        .into_text()
        .unwrap_or_else(|_| Text::raw(output.to_owned()));
    text.lines
        .into_iter()
        .map(|line| {
            let base = line.style;
            let mut out = Vec::new();
            let mut col = 0;
            for span in line.spans {
                let style = base.patch(span.style);
                for c in span.content.chars() {
                    match c {
                        '\t' => {
                            let n = TAB_WIDTH - col % TAB_WIDTH;
                            out.extend(std::iter::repeat_n((' ', style), n));
                            col += n;
                        }
                        c if c.is_control() => {}
                        c => {
                            out.push((c, style));
                            col += c.width().unwrap_or(0);
                        }
                    }
                }
            }
            out
        })
        .collect()
}

/// The text covered by `sel`. Wrapped rows are joined back into one line.
pub fn selected_text(rows: &Rows, sel: &Selection) -> String {
    let (start, end) = sel.range();
    let mut out = String::new();
    for r in start.0..=end.0.min(rows.lines.len().saturating_sub(1)) {
        let Some((from, to)) = sel.columns(r) else {
            continue;
        };
        if r > start.0 && !rows.continued[r] {
            out.push('\n');
        }
        let mut col = 0;
        for span in &rows.lines[r].spans {
            for c in span.content.chars() {
                let w = c.width().unwrap_or(0);
                if col < to && col + w.max(1) > from {
                    out.push(c);
                }
                col += w;
            }
        }
    }
    out
}

/// The characters of `text` within display columns `[from, to)`.
pub fn slice_columns(text: &str, from: usize, to: usize) -> String {
    let mut out = String::new();
    let mut col = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if col < to && col + w.max(1) > from {
            out.push(c);
        }
        col += w;
    }
    out
}

fn to_line(chars: Vec<(char, Style)>) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut cur: Option<Style> = None;
    for (c, style) in chars {
        if cur != Some(style) {
            if let Some(s) = cur {
                spans.push(Span::styled(std::mem::take(&mut buf), s));
            }
            cur = Some(style);
        }
        buf.push(c);
    }
    if let Some(s) = cur {
        spans.push(Span::styled(buf, s));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Local;

    fn snap(id: usize, output: &str) -> Snapshot {
        Snapshot {
            id,
            start: Local::now(),
            duration: Duration::ZERO,
            output: output.into(),
            code: Some(0),
            changed: false,
            runs: 1,
            last_seen: Local::now(),
            last_id: id,
        }
    }

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn wraps_and_expands_tabs() {
        let rows = build_rows(
            &snap(1, "a\tb\n0123456789\n"),
            None,
            None,
            &[],
            true,
            false,
            4,
        );
        let t: Vec<String> = rows.lines.iter().map(text).collect();
        assert_eq!(t, vec!["a   ", "    ", "b", "0123", "4567", "89"]);
        let rows = build_rows(&snap(1, "0123456789\nx"), None, None, &[], false, false, 4);
        assert_eq!(rows.lines.len(), 2);
        assert_eq!(rows.max_width, 10);
    }

    #[test]
    fn selection_text_joins_wrapped_rows() {
        // "0123456789" wraps into 3 rows at width 4, then "abc".
        let rows = build_rows(
            &snap(1, "0123456789\nabc\nxyz"),
            None,
            None,
            &[],
            true,
            false,
            4,
        );
        assert_eq!(rows.continued, vec![false, true, true, false, false]);
        let sel = |a, c| Selection {
            anchor: a,
            cursor: c,
            dragged: true,
        };
        // Both ends are inclusive.
        assert_eq!(selected_text(&rows, &sel((0, 2), (2, 0))), "2345678");
        assert_eq!(selected_text(&rows, &sel((3, 1), (1, 3))), "789\nab");
        assert_eq!(selected_text(&rows, &sel((2, 1), (4, 0))), "9\nabc\nx");
        // Dragging backwards gives the same text.
        assert_eq!(selected_text(&rows, &sel((4, 0), (2, 1))), "9\nabc\nx");
    }

    #[test]
    fn line_change_finds_first_and_count() {
        assert_eq!(line_change("a\nb\nc", "a\nb\nc"), None);
        assert_eq!(
            line_change("a\nb\nc", "a\nX\nc"),
            Some(Change { first: 2, lines: 1 })
        );
        assert_eq!(
            line_change("a\nb", "a\nX\nY\nZ"),
            Some(Change { first: 2, lines: 3 })
        );
        assert_eq!(
            line_change("a\nb\nc", "a"),
            Some(Change { first: 2, lines: 2 })
        );
    }

    #[test]
    fn highlights_differences() {
        let rows = build_rows(
            &snap(2, "abc\nxyz"),
            Some(&snap(1, "abd\nxyz")),
            None,
            &[],
            true,
            false,
            80,
        );
        let first = &rows.lines[0];
        assert_eq!(text(first), "abc");
        assert!(
            !first.spans[0]
                .style
                .add_modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            first
                .spans
                .last()
                .unwrap()
                .style
                .add_modifier
                .contains(Modifier::REVERSED)
        );
        assert_eq!(rows.lines[1].spans.len(), 1);
    }

    #[test]
    fn search_smart_case_and_ansi() {
        let out = "\x1b[31mError\x1b[0m one\nfine\nerror two";
        let rows = build_rows(
            &snap(1, out),
            None,
            Matcher::new("error", false).as_ref(),
            &[],
            true,
            false,
            80,
        );
        assert_eq!(text(&rows.lines[0]), "Error one");
        assert_eq!(rows.lines[0].spans[0].style.fg, Some(Color::Black)); // match overrides red
        assert_eq!(rows.matches, vec![0, 2]);
        let rows = build_rows(
            &snap(1, out),
            None,
            Matcher::new("Error", false).as_ref(),
            &[],
            true,
            false,
            80,
        );
        assert_eq!(rows.matches, vec![0]);
    }

    #[test]
    fn filters_leave_lines_out_but_differences_follow_line_numbers() {
        let prev = snap(1, "a 1\nb 1\nc 1");
        let cur = snap(2, "a 1\nb 2\nc 2");
        let not_a = [Matcher::new("!^a", true).unwrap()];
        let search = Matcher::new("2", false);
        let rows = build_rows(&cur, Some(&prev), search.as_ref(), &not_a, true, false, 80);
        assert_eq!(
            rows.lines.iter().map(text).collect::<Vec<_>>(),
            ["b 2", "c 2"]
        );
        assert_eq!((rows.shown, rows.total), (2, 3));
        // "b 2" is compared with line 2 of the previous output ("b 1"), not the first
        // line shown before it: only the "2" differs
        let reversed = |s: &Span| s.style.add_modifier.contains(Modifier::REVERSED);
        assert!(!reversed(&rows.lines[0].spans[0]));
        assert!(reversed(rows.lines[0].spans.last().unwrap()));
        // The search only finds what is shown
        assert_eq!(rows.matches, vec![0, 1]);
        // Filters stack: a line must pass them all
        let both = [
            Matcher::new("b|c", true).unwrap(),
            Matcher::new("!c", true).unwrap(),
        ];
        let rows = build_rows(&cur, None, None, &both, true, false, 80);
        assert_eq!(rows.lines.iter().map(text).collect::<Vec<_>>(), ["b 2"]);
        // Matched against the text as shown: colors and tabs don't get in the way
        let colored = snap(3, "\x1b[31merror\x1b[0m\tdisk\nok");
        let error = [Matcher::new("error +disk", true).unwrap()];
        let rows = build_rows(&colored, None, None, &error, true, false, 80);
        assert_eq!((rows.shown, rows.total), (1, 2));
    }

    #[test]
    fn line_numbers_count_every_output_line() {
        // The numbers take "  1 │ " (at least 3 digits) from the width: text wraps at 4
        let out = snap(1, "a\n0123456789\nb\nc");
        let not_b = [Matcher::new("!^b$", true).unwrap()];
        let rows = build_rows(&out, None, None, &not_b, true, true, 10);
        assert_eq!(rows.gutter, 6);
        assert_eq!(
            rows.lines.iter().map(text).collect::<Vec<_>>(),
            ["a", "0123", "4567", "89", "c"]
        );
        // A wrapped line's rows share its number, and the hidden line keeps its own
        assert_eq!(rows.line_numbers, [1, 2, 2, 2, 4]);
        assert_eq!(rows.continued, [false, false, true, true, false]);
        // A digit more from line 1000 on; no room taken without numbers
        let long: String = (1..=1000).map(|i| format!("{i}\n")).collect();
        assert_eq!(
            build_rows(&snap(2, &long), None, None, &[], true, true, 80).gutter,
            7
        );
        assert_eq!(build_rows(&out, None, None, &[], true, false, 10).gutter, 0);
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;
    use chrono::Local;
    use clap::Parser;

    fn app(extra: &[&str]) -> App {
        // A huge interval: the runner's single run finishes into a dropped channel.
        let mut args = vec!["monitor", "-n", "1h"];
        args.extend_from_slice(extra);
        args.push("true");
        let cli = Cli::try_parse_from(args).unwrap();
        let (runner, _rx) = Runner::start(&cli);
        App::new(&cli, runner)
    }

    fn done(app: &mut App, id: usize, output: &str, code: i32) {
        let t = Local::now();
        app.on_msg(Msg::Finished(Snapshot {
            id,
            start: t,
            duration: Duration::ZERO,
            output: output.into(),
            code: Some(code),
            changed: false,
            runs: 1,
            last_seen: t,
            last_id: id,
        }));
    }

    fn ids(app: &App) -> Vec<(usize, usize)> {
        app.history.iter().map(|s| (s.id, s.runs)).collect()
    }

    #[test]
    fn ctrl_or_alt_with_a_letter_does_only_its_own_binding() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let mut a = app(&[]);
        done(&mut a, 1, &"line\n".repeat(100), 0);
        let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
        term.draw(|f| crate::ui::draw(f, &mut a, "host")).unwrap();
        let (ctrl, alt) = (KeyModifiers::CONTROL, KeyModifiers::ALT);
        let key =
            |a: &mut App, c: char, m: KeyModifiers| a.on_key(KeyEvent::new(KeyCode::Char(c), m));
        // Not the plain key's action: ctrl-q and alt-q don't quit, ctrl-w doesn't wrap, ...
        for (c, m) in [
            ('q', ctrl),
            ('q', alt),
            ('w', ctrl),
            ('s', ctrl),
            ('d', alt),
            ('t', ctrl),
            ('b', alt),
            (' ', ctrl),
            ('G', alt),
        ] {
            key(&mut a, c, m);
        }
        assert!(a.exit.is_none() && !a.wrap && !a.suspended && !a.diff && !a.bell);
        assert!(a.show_title && !a.time_machine() && a.scroll_y == 0);
        // Their own bindings do: paging, and ctrl-c quits
        let half = (a.view_height / 2).max(1);
        key(&mut a, 'd', ctrl);
        assert_eq!(a.scroll_y, half);
        key(&mut a, 'u', ctrl);
        assert_eq!(a.scroll_y, 0);
        key(&mut a, 'f', ctrl);
        assert_eq!(a.scroll_y, a.view_height);
        key(&mut a, 'b', ctrl);
        assert_eq!(a.scroll_y, 0);
        // Ctrl and alt together are AltGr, which types the character: w wraps
        key(&mut a, 'w', ctrl | alt);
        assert!(a.wrap);
        key(&mut a, 'c', ctrl);
        assert!(a.exit.is_some());
    }

    #[test]
    fn merges_unchanged_runs() {
        let mut a = app(&[]);
        for (id, out, code) in [
            (1, "a", 0),
            (2, "a", 0),
            (3, "b", 0),
            (4, "b", 0),
            (5, "b", 1),
            (6, "a", 0),
        ] {
            done(&mut a, id, out, code);
        }
        // Same output but a different exit status still counts as a change.
        assert_eq!(ids(&a), vec![(1, 2), (3, 2), (5, 1), (6, 1)]);
    }

    #[test]
    fn merges_out_of_order_runs() {
        let mut a = app(&[]);
        done(&mut a, 1, "a", 0);
        done(&mut a, 3, "b", 0);
        done(&mut a, 2, "b", 0); // finishes late, same as its newer neighbour
        assert_eq!(ids(&a), vec![(1, 1), (2, 2)]);
        assert!(a.history[1].changed);
    }

    #[test]
    fn keep_unchanged_records_every_run() {
        let mut a = app(&["--keep-unchanged"]);
        for id in 1..=3 {
            done(&mut a, id, "same", 0);
        }
        assert_eq!(a.history.len(), 3);
        // Unchanged results share one buffer.
        assert!(Arc::ptr_eq(&a.history[0].output, &a.history[2].output));
        assert_eq!(a.history_bytes, 4);
    }

    #[test]
    fn output_is_cleaned_like_track() {
        assert_eq!(clean_output("10%\r20%\r100%\ndone\n"), "100%\ndone\n");
        assert_eq!(
            clean_output("a \x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\ b"),
            "a link b"
        );
        // Lines are counted as they are shown
        let c = line_change("x\r1\nsame\n", "x\r2\nsame\n").unwrap();
        assert_eq!((c.first, c.lines), (1, 1));
    }

    #[test]
    fn late_run_does_not_pass_a_newer_merged_one() {
        let mut a = app(&["-p", "-e"]);
        done(&mut a, 1, "ok\n", 0);
        done(&mut a, 3, "ok\n", 0); // merged into snapshot 1
        done(&mut a, 2, "timeout\n", 1); // started earlier, finished last
        assert_eq!(&*a.current().unwrap().output, "ok\n");
        assert!(a.exit.is_none());
    }

    #[test]
    fn huge_intervals_are_errors_not_panics() {
        assert!(Cli::try_parse_from(["monitor", "-n", "1e20", "true"]).is_err());
        assert!(Cli::try_parse_from(["monitor", "-n", "1e19", "true"]).is_ok());
    }

    #[test]
    fn n_steps_through_every_match_and_wraps() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
        let press = |a: &mut App, c: KeyCode| a.on_key(KeyEvent::new(c, KeyModifiers::NONE));
        let mut a = app(&[]);
        let out: String = (1..=100).map(|i| format!("{i}\n")).collect();
        done(&mut a, 1, &out, 0);
        let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
        let mut draw = |a: &mut App| {
            term.draw(|f| crate::ui::draw(f, a, "host")).unwrap();
        };
        draw(&mut a);
        press(&mut a, KeyCode::Char('/'));
        press(&mut a, KeyCode::Char('9'));
        press(&mut a, KeyCode::Enter);
        draw(&mut a);
        // 9, 19, …, 89, 90 … 99: 19 matches, the last ten on the last screen
        let mut seen = vec![a.match_position()];
        for _ in 0..19 {
            press(&mut a, KeyCode::Char('n'));
            draw(&mut a);
            seen.push(a.match_position());
        }
        let expected: Vec<_> = (0..19).chain([0]).map(|i| (Some(i), 19)).collect();
        assert_eq!(seen, expected);
        assert_eq!(
            a.message.as_deref(),
            Some("Search hit BOTTOM, continuing at TOP")
        );
        // The current match's row is highlighted
        assert_eq!(a.current_match_row(), Some(8));
    }

    #[test]
    fn filter_box_adds_filters_and_esc_removes_them_last() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
        let key = |a: &mut App, c: KeyCode, m: KeyModifiers| a.on_key(KeyEvent::new(c, m));
        let press = |a: &mut App, c: KeyCode| key(a, c, KeyModifiers::NONE);
        let type_text = |a: &mut App, s: &str| s.chars().for_each(|c| press(a, KeyCode::Char(c)));
        let mut a = app(&[]);
        done(&mut a, 1, "ok one\nerror two\nok three\nerror four\n", 0);
        let mut term = Terminal::new(TestBackend::new(100, 12)).unwrap();
        // Draws a frame; returns the lines shown and the output panel's title row
        let mut draw = |a: &mut App| {
            term.draw(|f| crate::ui::draw(f, a, "host")).unwrap();
            let buf = term.backend().buffer();
            let title: String = (0..100).map(|x| buf[(x, 1)].symbol()).collect();
            let rows = a.cached_rows().unwrap().lines.iter();
            let shown: Vec<String> = rows
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect();
            (shown, title)
        };

        press(&mut a, KeyCode::Char('&'));
        assert!(a.filter_open);
        type_text(&mut a, "error");
        press(&mut a, KeyCode::Enter);
        assert_eq!(draw(&mut a).0, ["error two", "error four"]);
        // `!` hides, and filters stack
        press(&mut a, KeyCode::Char('&'));
        type_text(&mut a, "!four");
        press(&mut a, KeyCode::Enter);
        let (shown, title) = draw(&mut a);
        assert_eq!(shown, ["error two"]);
        assert!(
            title.contains("filter: error & !four  1 of 4 lines"),
            "{title}"
        );

        // esc: the search highlights first, then back to the live view, then the
        // newest filter
        press(&mut a, KeyCode::Char('/'));
        type_text(&mut a, "two");
        press(&mut a, KeyCode::Enter);
        press(&mut a, KeyCode::Char(' '));
        assert!(a.time_machine());
        press(&mut a, KeyCode::Esc);
        assert!(a.search_hidden && a.time_machine() && a.filters.len() == 2);
        press(&mut a, KeyCode::Esc);
        assert!(!a.time_machine() && a.filters.len() == 2);
        press(&mut a, KeyCode::Esc);
        assert_eq!(a.message.as_deref(), Some("Filter removed: !four"));
        assert_eq!(draw(&mut a).0, ["error two", "error four"]);

        // An empty enter removes them all; ctrl-c in the box cancels instead of quitting
        press(&mut a, KeyCode::Char('&'));
        press(&mut a, KeyCode::Enter);
        assert_eq!(a.message.as_deref(), Some("All filters cleared"));
        assert_eq!(draw(&mut a).0.len(), 4);
        press(&mut a, KeyCode::Char('&'));
        key(&mut a, KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!a.filter_open && a.exit.is_none());
    }

    #[test]
    fn line_numbers_stay_left_of_the_text() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::buffer::Buffer;
        use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
        let press = |a: &mut App, c: KeyCode| a.on_key(KeyEvent::new(c, KeyModifiers::NONE));
        let click = |a: &mut App, column: u16, row: u16| {
            a.on_mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column,
                row,
                modifiers: KeyModifiers::NONE,
            })
        };
        let mut a = app(&["-N"]);
        let dashes = "-".repeat(60);
        done(&mut a, 1, &format!("one {dashes}\ntwo\nthree\n"), 0);
        a.filters.push(Matcher::new("!two", true).unwrap());
        let mut term = Terminal::new(TestBackend::new(40, 8)).unwrap();
        let mut draw = |a: &mut App| {
            term.draw(|f| crate::ui::draw(f, a, "host")).unwrap();
            term.backend().buffer().clone()
        };
        // Screen row y (the output starts at row 2, after the header and the border)
        let row = |buf: &Buffer, y: u16| (0..40).map(|x| buf[(x, y)].symbol()).collect::<String>();

        let buf = draw(&mut a);
        assert!(
            row(&buf, 2).starts_with("│  1 │ one ---"),
            "{}",
            row(&buf, 2)
        );
        // Line 2 is filtered out; line 3 keeps its number
        assert!(row(&buf, 3).starts_with("│  3 │ three"), "{}", row(&buf, 3));

        // Scrolling sideways moves the text, not the numbers
        press(&mut a, KeyCode::Char('l'));
        let buf = draw(&mut a);
        assert!(row(&buf, 2).starts_with("│  1 │ ----"), "{}", row(&buf, 2));
        // Clicks map past the numbers: on them, to the first column shown
        click(&mut a, 2, 3);
        assert_eq!(a.selection.map(|s| s.anchor), Some((1, 4)));
        click(&mut a, 9, 2);
        assert_eq!(a.selection.map(|s| s.anchor), Some((0, 6)));

        // The current match's number is yellow, and its row is highlighted right of it
        press(&mut a, KeyCode::Char('/'));
        for c in "three".chars() {
            press(&mut a, KeyCode::Char(c));
        }
        press(&mut a, KeyCode::Enter);
        let buf = draw(&mut a);
        assert_eq!(buf[(3, 3)].fg, Color::Rgb(204, 178, 85));
        assert_eq!(buf[(20, 3)].bg, Color::Rgb(45, 55, 75));
        assert_eq!(buf[(6, 3)].bg, Color::Reset);

        // A wrapped line is numbered on its first row only
        press(&mut a, KeyCode::Char('w'));
        let buf = draw(&mut a);
        let rows: Vec<String> = (2..5).map(|y| row(&buf, y)).collect();
        assert!(rows[0].starts_with("│  1 │ one ---"), "{rows:?}");
        assert!(rows[1].starts_with("│    │ ----"), "{rows:?}");
        assert!(rows[2].starts_with("│  3 │ three"), "{rows:?}");

        // # hides them
        press(&mut a, KeyCode::Char('#'));
        assert!(row(&draw(&mut a), 2).starts_with("│one ---"));
    }

    #[test]
    fn colon_goes_to_a_line_number() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
        fn press(a: &mut App, c: KeyCode) {
            a.on_key(KeyEvent::new(c, KeyModifiers::NONE));
        }
        fn draw(a: &mut App, term: &mut Terminal<TestBackend>) -> String {
            term.draw(|f| crate::ui::draw(f, a, "host")).unwrap();
            let buf = term.backend().buffer();
            (0..60).map(|x| buf[(x, 2)].symbol()).collect()
        }
        // Types `:text` and enter, then draws the frame that makes the jump
        fn goto(a: &mut App, term: &mut Terminal<TestBackend>, text: &str) {
            press(a, KeyCode::Char(':'));
            text.chars().for_each(|c| press(a, KeyCode::Char(c)));
            press(a, KeyCode::Enter);
            draw(a, term);
        }
        let mut a = app(&[]);
        let out: String = (1..=100).map(|i| format!("{i}\n")).collect();
        done(&mut a, 1, &out, 0);
        // 20 output rows
        let mut term = Terminal::new(TestBackend::new(60, 24)).unwrap();
        draw(&mut a, &mut term);

        press(&mut a, KeyCode::Char(':'));
        assert!(draw(&mut a, &mut term).contains(" Go to line "));
        press(&mut a, KeyCode::Esc);
        assert!(!a.goto_open);
        // The line goes to the middle of the view, or as close as the ends allow
        goto(&mut a, &mut term, "70");
        assert_eq!(a.scroll_y, 69 - 10);
        goto(&mut a, &mut term, "95");
        assert_eq!(a.scroll_y, 100 - 20);
        goto(&mut a, &mut term, " 7 ");
        assert_eq!((a.scroll_y, a.message.as_deref()), (0, None));
        for (text, message) in [
            ("500", "Line 500 is past the end (last is 100)"),
            ("0", "Invalid line number: 0"),
            ("abc", "Invalid line number: abc"),
        ] {
            goto(&mut a, &mut term, text);
            assert_eq!(a.message.as_deref(), Some(message));
        }

        // A line the filters hide gives the next line shown: 1–49, then 60 at row 49
        a.filters.push(Matcher::new("!^5.$", true).unwrap());
        goto(&mut a, &mut term, "55");
        assert_eq!(
            a.message.as_deref(),
            Some("Line 55 is hidden by the filter")
        );
        assert_eq!(a.scroll_y, 49 - 10);
        a.filters.clear();

        // Wrapped lines take two rows each here: line 30 starts at row 58
        let wide: String = (1..=100).map(|i| format!("{i:<70}\n")).collect();
        done(&mut a, 2, &wide, 0);
        press(&mut a, KeyCode::Char('w'));
        goto(&mut a, &mut term, "30");
        assert_eq!(a.scroll_y, 58 - 10);

        // ctrl-c in the box cancels it instead of quitting
        press(&mut a, KeyCode::Char(':'));
        a.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(!a.goto_open && a.exit.is_none());
    }
}
