use chrono::Local;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState,
};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{App, Selection};
use crate::cli::{format_bytes, format_interval};
use crate::matcher::Matcher;

// Styling follows git-graph: fixed RGB colors (not terminal theme colors,
// which vary between terminals) chosen to stay legible on dark backgrounds,
// a cyan accent for focus and keys, and dark gray for secondary text.
const ACCENT: Color = Color::Cyan;
const DIM: Color = Color::DarkGray;
/// A result's start time identifies it, like a commit hash in git-graph.
const TIME: Color = Color::Yellow;
const BLUE: Color = Color::Rgb(94, 149, 217);
const GREEN: Color = Color::Rgb(102, 187, 102);
const RED: Color = Color::Rgb(217, 106, 106);
const MAGENTA: Color = Color::Rgb(200, 115, 200);
const YELLOW: Color = Color::Rgb(204, 178, 85);
const SELECTED_BG: Color = Color::Rgb(45, 55, 75);
const SELECTION_BG: Color = Color::Rgb(70, 90, 130);

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const HISTORY_WIDTH: u16 = 20;

pub fn draw(f: &mut Frame, app: &mut App, hostname: &str) {
    let [header, main, footer] = Layout::vertical([
        Constraint::Length(if app.show_title { 1 } else { 0 }),
        Constraint::Min(3),
        Constraint::Length(1),
    ])
    .areas(f.area());

    // The history panel is only useful while browsing it.
    let hist_w = if app.time_machine() && main.width >= 50 {
        HISTORY_WIDTH
    } else {
        0
    };
    let [output, history] =
        Layout::horizontal([Constraint::Min(1), Constraint::Length(hist_w)]).areas(main);

    if app.show_title {
        draw_header(f, app, header, hostname);
    }
    draw_output(f, app, output);
    app.history_area = if hist_w > 0 { history } else { Rect::default() };
    if hist_w > 0 {
        draw_history(f, app, history);
    }
    draw_footer(f, app, footer);
    if app.search_open {
        draw_search(f, app);
    }
    if app.filter_open {
        draw_filter(f, app);
    }
    if app.goto_open {
        draw_goto(f, app);
    }
    if app.show_help {
        draw_help(f, app);
    }
}

/// The search box, the same as in track and git-graph.
fn draw_search(f: &mut Frame, app: &App) {
    let info = (!app.editor.text().is_empty()).then(|| match app.match_position().1 {
        0 => Span::styled("no match", Style::new().fg(RED)),
        1 => Span::styled("1 match", Style::new().fg(DIM)),
        n => Span::styled(format!("{n} matches"), Style::new().fg(DIM)),
    });
    draw_input(
        f,
        "Search",
        "\u{f002}",
        app.editor.text(),
        app.editor.cursor(),
        info,
        &[("enter", "search"), ("↑/↓", "history"), ("esc", "cancel")],
    );
}

/// The filter box, the same as track's.
fn draw_filter(f: &mut Frame, app: &App) {
    draw_input(
        f,
        "Filter",
        "\u{f0b0}",
        app.editor.text(),
        app.editor.cursor(),
        None,
        &[
            ("enter", "add"),
            ("!pat", "exclude"),
            ("empty", "clear all"),
            ("esc", "cancel"),
        ],
    );
}

/// The go-to-line box, the same as track's.
fn draw_goto(f: &mut Frame, app: &App) {
    draw_input(
        f,
        "Go to line",
        "#",
        app.editor.text(),
        app.editor.cursor(),
        None,
        &[("enter", "jump"), ("esc", "cancel")],
    );
}

/// A one-line input box: rounded border, centered title, icon, block cursor,
/// optional info on the right and key hints in the bottom border.
fn draw_input(
    f: &mut Frame,
    title: &str,
    icon: &str,
    text: &str,
    cursor: usize,
    info: Option<Span<'static>>,
    hints: &[(&str, &str)],
) -> Option<Rect> {
    let full = f.area();
    let width = full.width.saturating_sub(4).min(60);
    if width < 10 || full.height < 3 {
        return None;
    }
    let area = Rect {
        x: full.x + (full.width - width) / 2,
        y: full.y + 2.min(full.height - 3),
        width,
        height: 3,
    };
    let mut hint_spans = vec![Span::raw(" ")];
    for (i, (k, v)) in hints.iter().enumerate() {
        if i > 0 {
            hint_spans.push(Span::styled(" · ", Style::new().fg(DIM)));
        }
        hint_spans.push(Span::styled(k.to_string(), Style::new().fg(ACCENT)));
        hint_spans.push(Span::styled(format!(" {v}"), Style::new().fg(DIM)));
    }
    hint_spans.push(Span::raw(" "));
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Line::styled(format!(" {title} "), Style::new().fg(ACCENT)).centered())
        .title_bottom(Line::from(hint_spans).centered());
    let inner = block.inner(area);
    clear_popup(f, area);
    f.render_widget(block, area);

    let info_width = info.as_ref().map_or(0, |s| s.width() as u16 + 1);
    let [input, info_area] =
        Layout::horizontal([Constraint::Min(1), Constraint::Length(info_width)]).areas(inner);
    // Keep the cursor in view: drop characters from the start of long input
    let room = (input.width as usize).saturating_sub(4);
    let (mut before, after) = text.split_at(cursor);
    while Line::raw(before).width() > room {
        let mut chars = before.chars();
        chars.next();
        before = chars.as_str();
    }
    let mut after_chars = after.chars();
    let spans = vec![
        Span::styled(format!(" {icon} "), Style::new().fg(ACCENT)),
        Span::raw(before.to_string()),
        match after_chars.next() {
            Some(c) => Span::styled(c.to_string(), Style::new().reversed()),
            None => Span::styled("█", Style::new().fg(ACCENT)),
        },
        Span::raw(after_chars.as_str().to_string()),
    ];
    f.render_widget(Line::from(spans), input);
    if let Some(info) = info {
        f.render_widget(Line::from(info).right_aligned(), info_area);
    }
    Some(area)
}

fn draw_header(f: &mut Frame, app: &App, area: Rect, hostname: &str) {
    let mut status = vec![
        Span::styled("  every ", Style::new().fg(DIM)),
        Span::styled(format_interval(app.interval), Style::new().fg(BLUE)),
    ];
    if app.precise {
        status.push(Span::styled(" (precise)", Style::new().fg(DIM)));
    }
    // The toggles that are on, like track's header (d / b / w turn them on and off).
    let flags: Vec<&str> = [(app.diff, "diff"), (app.bell, "bell"), (app.wrap, "wrap")]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
    if !flags.is_empty() {
        status.push(Span::styled(
            format!("  {}", flags.join(" · ")),
            Style::new().fg(DIM),
        ));
    }
    let right = format!("{hostname}  {} ", Local::now().format("%Y-%m-%d %H:%M:%S"));
    let line = header("monitor", &app.command, status, right, area.width);
    f.render_widget(line, area);
}

/// The header line, the same in track, monitor and git-graph: the tool's name, then
/// `source` (cut short with "…" when space runs out), then `status`, and `right` at the
/// right edge when everything fits.
fn header(
    name: &str,
    source: &str,
    status: Vec<Span<'static>>,
    right: String,
    width: u16,
) -> Line<'static> {
    let width = width as usize;
    let badge = format!(" {name} ");
    let fixed = badge.width() + 1 + status.iter().map(Span::width).sum::<usize>();
    let mut spans = vec![
        Span::styled(badge, Style::new().bg(ACCENT).fg(Color::Black)),
        Span::raw(" "),
        Span::raw(fit(source, width.saturating_sub(fixed))),
    ];
    spans.extend(status);
    let used: usize = spans.iter().map(Span::width).sum();
    let right_width = right.width();
    if used + 1 + right_width <= width {
        spans.push(Span::raw(" ".repeat(width - used - right_width)));
        spans.push(Span::styled(right, Style::new().fg(DIM)));
    }
    Line::from(spans)
}

/// `text` cut to at most `width` display columns, ending in "…" when it was cut. Widths
/// are measured per grapheme cluster, the way ratatui draws them. The same in track,
/// monitor and git-graph.
fn fit(text: &str, width: usize) -> String {
    let total: usize = text.graphemes(true).map(UnicodeWidthStr::width).sum();
    if total <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for g in text.graphemes(true) {
        let w = g.width();
        if used + w + 1 > width {
            break;
        }
        out.push_str(g);
        used += w;
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/// Clears `area` for a popup (search box, help, picker). A double-width character (CJK)
/// half under the popup's left edge is replaced by a space: a terminal can't show half
/// of it, and ratatui would print it whole, over the popup's left border. The same in
/// track, monitor and git-graph.
fn clear_popup(f: &mut Frame, area: Rect) {
    f.render_widget(Clear, area);
    let buf = f.buffer_mut();
    if area.x > buf.area.x {
        for y in area.top()..area.bottom() {
            let cell = &mut buf[(area.x - 1, y)];
            if cell.symbol().width() > 1 {
                cell.set_symbol(" ");
            }
        }
    }
}

fn panel<'a>(title: impl Into<Line<'a>>, focused: bool) -> Block<'a> {
    let mut title: Line = title.into();
    if focused && title.spans.len() == 1 {
        title = title.style(Style::new().fg(ACCENT));
    }
    Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(if focused { ACCENT } else { DIM }))
        .title(title)
}

/// Live / time machine / suspended, plus a spinner while a run is in progress.
fn mode_line(app: &App) -> Line<'static> {
    let mut spans = vec![];
    if !app.running.is_empty() {
        let i = (Local::now().timestamp_millis() / 100) as usize % SPINNER.len();
        spans.push(Span::styled(
            format!(" {}", SPINNER[i]),
            Style::new().fg(ACCENT),
        ));
    }
    if app.time_machine() {
        spans.push(Span::styled(" ◆ time machine", Style::new().fg(MAGENTA)));
    } else {
        spans.push(Span::styled(" ● live", Style::new().fg(GREEN)));
    }
    if app.suspended {
        spans.push(Span::styled(" · suspended", Style::new().fg(YELLOW)));
    }
    // The search and the current match; dimmed while its highlights are hidden.
    if let (Some(search), false) = (&app.search, app.search_open) {
        let count = match app.match_position() {
            _ if app.search_hidden => "hidden".to_string(),
            (_, 0) => "no match".to_string(),
            (Some(i), n) => format!("{}/{n}", i + 1),
            (None, 1) => "1 match".to_string(),
            (None, n) => format!("{n} matches"),
        };
        let style = if app.search_hidden { DIM } else { YELLOW };
        spans.insert(
            0,
            Span::styled(format!(" /{}", search.label()), Style::new().fg(style)),
        );
        spans.insert(1, Span::styled(format!("  {count} "), Style::new().fg(DIM)));
    }
    spans.push(Span::raw(" "));
    Line::from(spans).alignment(Alignment::Right)
}

fn draw_output(f: &mut Frame, app: &mut App, area: Rect) {
    // Lay out the rows (and do pending search jumps) first, so the title's
    // match count describes this frame.
    let inner = area.inner(Margin {
        vertical: 1,
        horizontal: 1,
    });
    app.view_height = inner.height as usize;
    app.output_area = inner;
    let gutter = app.rows(inner.width).map(|r| r.gutter);
    let has_rows = gutter.is_some();
    // Line numbers on the left, where scrolling sideways leaves them, as in track
    let [numbers_area, content] = Layout::horizontal([
        Constraint::Length(gutter.unwrap_or(0) as u16),
        Constraint::Min(1),
    ])
    .areas(inner);
    app.view_width = content.width as usize;
    app.content_area = content;
    if has_rows {
        app.after_layout();
    }

    let change = app.change();
    let title = match app.current() {
        Some(s) => {
            let sep = || Span::styled(" · ", Style::new().fg(DIM));
            let mut spans = vec![
                Span::raw(" "),
                Span::styled(
                    s.start.format("%H:%M:%S%.3f").to_string(),
                    Style::new().fg(TIME),
                ),
                sep(),
                Span::styled(format_duration(s.duration), Style::new().fg(DIM)),
                sep(),
                match s.code {
                    Some(0) => Span::styled("exit 0", Style::new().fg(GREEN)),
                    Some(c) => Span::styled(format!("exit {c}"), Style::new().fg(RED)),
                    None => Span::styled("failed", Style::new().fg(RED)),
                },
            ];
            if let Some(c) = change {
                // Say where it changed: the change may be scrolled out of view.
                let text = match c.lines {
                    1 => format!("changed: line {}", c.first),
                    n => format!("changed: {n} lines from line {}", c.first),
                };
                spans.push(sep());
                spans.push(Span::styled(text, Style::new().fg(YELLOW)));
            }
            if s.runs > 1 {
                // Unchanged runs were merged into this result.
                spans.push(sep());
                spans.push(Span::styled(
                    format!("×{} until {}", s.runs, s.last_seen.format("%H:%M:%S")),
                    Style::new().fg(DIM),
                ));
            }
            // The filters and how many lines they leave, as in track's title
            if !app.filters.is_empty() {
                let labels: Vec<String> = app.filters.iter().map(Matcher::label).collect();
                spans.push(Span::styled(
                    format!("  filter: {}", labels.join(" & ")),
                    Style::new().fg(MAGENTA),
                ));
                if let Some(r) = app.cached_rows() {
                    spans.push(Span::styled(
                        format!("  {} of {} lines", r.shown, r.total),
                        Style::new().fg(DIM),
                    ));
                }
            }
            spans.push(Span::raw(" "));
            Line::from(spans)
        }
        None => Line::raw(" Output "),
    };
    let block = panel(title, !app.time_machine()).title(mode_line(app));
    f.render_widget(block, area);

    if !has_rows {
        let msg = if app.running.is_empty() {
            "No output yet"
        } else {
            "Waiting for first run…"
        };
        f.render_widget(
            Paragraph::new(msg)
                .style(Style::new().fg(DIM))
                .alignment(Alignment::Center),
            inner,
        );
        return;
    }

    let current = app.current_match_row();
    let rows = app.cached_rows().expect("rows built above");
    if rows.lines.is_empty() && rows.total > 0 {
        // The same words as track's
        f.render_widget(
            Paragraph::new("no lines match the filter (esc removes it)")
                .style(Style::new().fg(DIM))
                .alignment(Alignment::Center),
            inner,
        );
        return;
    }
    let total = rows.lines.len();
    let height = inner.height as usize;
    let end = (app.scroll_y + height).min(total);
    let first = app.scroll_y.min(end);
    let visible: Vec<Line> = rows.lines[first..end]
        .iter()
        .enumerate()
        .map(|(i, line)| match app.selection {
            Some(sel) => highlight_selection(line, &sel, first + i),
            None => line.clone(),
        })
        .collect();
    // Line numbers, as in track: the current match's in yellow, and none on the rows
    // that continue a wrapped line
    if numbers_area.width > 0 {
        let digits = rows.gutter.saturating_sub(3);
        let current_line = current.map(|r| rows.line_numbers[r]);
        let numbers: Vec<Line> = (first..end)
            .map(|r| {
                let n = rows.line_numbers[r];
                let starts_line = !rows.continued[r];
                let num = if starts_line {
                    n.to_string()
                } else {
                    String::new()
                };
                let color = if starts_line && current_line == Some(n) {
                    YELLOW
                } else {
                    DIM
                };
                Line::from(vec![
                    Span::styled(format!("{num:>digits$}"), Style::new().fg(color)),
                    Span::styled(" │", Style::new().fg(DIM)),
                ])
            })
            .collect();
        f.render_widget(Paragraph::new(numbers), numbers_area);
    }
    // The current search match's row, across the text's width like git-graph's
    // selected commit; painted first, so the text (and match highlights) go on top
    if let Some(row) = current.filter(|r| (first..end).contains(r)) {
        let y = content.y + (row - first) as u16;
        f.buffer_mut().set_style(
            Rect::new(content.x, y, content.width, 1),
            Style::new().bg(SELECTED_BG),
        );
    }
    let hscroll = u16::try_from(app.scroll_x).unwrap_or(u16::MAX);
    f.render_widget(Paragraph::new(visible).scroll((0, hscroll)), content);

    draw_scroll(f, area, !app.time_machine(), app.scroll_y, height, total);
}

/// The style of selected text. Reverse video (used for differences) is dropped,
/// or it would swap the selection background into the text color.
fn selected_style(style: Style) -> Style {
    style.remove_modifier(Modifier::REVERSED).bg(SELECTION_BG)
}

/// Gives the selected columns of `line` (content row `row`) a selection background.
fn highlight_selection(line: &Line<'static>, sel: &Selection, row: usize) -> Line<'static> {
    let Some((from, to)) = sel.columns(row) else {
        return line.clone();
    };
    let mut spans = Vec::new();
    let mut col = 0;
    for span in &line.spans {
        let mut plain = String::new();
        let mut marked = String::new();
        for c in span.content.chars() {
            let w = c.width().unwrap_or(0);
            let inside = col < to && col + w.max(1) > from;
            // Flush when switching between selected and unselected text.
            if inside && !plain.is_empty() {
                spans.push(Span::styled(std::mem::take(&mut plain), span.style));
            } else if !inside && !marked.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut marked),
                    selected_style(span.style),
                ));
            }
            if inside {
                marked.push(c)
            } else {
                plain.push(c)
            }
            col += w;
        }
        if !plain.is_empty() {
            spans.push(Span::styled(plain, span.style));
        }
        if !marked.is_empty() {
            spans.push(Span::styled(marked, selected_style(span.style)));
        }
    }
    Line::from(spans)
}

fn draw_history(f: &mut Frame, app: &mut App, area: Rect) {
    let n = app.history.len();
    let items: Vec<ListItem> = app
        .history
        .iter()
        .rev()
        .map(|s| {
            // Failed runs are red; with --keep-unchanged, repeats of the
            // previous output are dimmed.
            let time = if !s.success() {
                Style::new().fg(RED)
            } else if s.changed || s.runs > 1 {
                Style::new().fg(TIME)
            } else {
                Style::new().fg(DIM)
            };
            let runs = if s.runs > 1 {
                format!(" ×{}", s.runs)
            } else {
                String::new()
            };
            ListItem::new(Line::from(vec![
                Span::styled(s.start.format("%H:%M:%S").to_string(), time),
                Span::styled(runs, Style::new().fg(DIM)),
            ]))
        })
        .collect();

    let block = panel(format!(" History ({n}) "), true).title_bottom(
        Line::styled(
            format!(" {} ", format_bytes(app.history_bytes)),
            Style::new().fg(DIM),
        )
        .alignment(Alignment::Right),
    );
    let list = List::new(items)
        .block(block)
        .highlight_style(Style::new().bg(SELECTED_BG))
        .highlight_symbol("▶ ");
    let mut state = ListState::default()
        .with_selected(app.current_index().map(|cur| n - 1 - cur))
        .with_offset(app.history_offset);
    f.render_stateful_widget(list, area, &mut state);
    // Keep the scroll position so the list doesn't jump and clicks map to rows.
    app.history_offset = state.offset();

    // Highlight selected text (columns start after the 2-cell "▶ " marker).
    let Some(sel) = app.history_selection.filter(|s| s.dragged) else {
        return;
    };
    let inner = area.inner(Margin {
        vertical: 1,
        horizontal: 1,
    });
    let buf = f.buffer_mut();
    for y in inner.y..inner.bottom() {
        let row = app.history_offset + (y - inner.y) as usize;
        let (Some((from, to)), Some(text)) = (sel.columns(row), app.history_row_text(row)) else {
            continue;
        };
        let to = to.min(Line::raw(text).width());
        for col in from..to {
            let x = inner.x + 2 + col as u16;
            if x < inner.right() {
                let cell = &mut buf[(x, y)];
                cell.set_style(selected_style(cell.style()));
            }
        }
    }
}

/// Footer key hints, the same in track, monitor, git-graph and claude-sessions: movement,
/// search, the tool's own keys, then `esc back`, `? help` and `q quit` last. When the line
/// is too narrow, the hints before those last ones are dropped from the end backwards (the
/// tool's own keys first), so back, help and quit stay visible as long as they fit.
fn footer_hints(keys: &[(&str, &str)], width: u16) -> Line<'static> {
    let hint_width = |(k, v): &(&str, &str)| Line::raw(*k).width() + Line::raw(*v).width() + 3;
    // A leading space and two between hints: no trailing spaces needed
    let needed =
        |keys: &[(&str, &str)]| keys.iter().map(hint_width).sum::<usize>().saturating_sub(1);
    let mut keys = keys.to_vec();
    let last = keys
        .iter()
        .rev()
        .take_while(|(k, _)| matches!(*k, "esc" | "?" | "q"))
        .count();
    while keys.len() > last && needed(&keys) > width as usize {
        keys.remove(keys.len() - last - 1);
    }
    // Too narrow even for those: back, then help, then quit go (never half a hint)
    while !keys.is_empty() && needed(&keys) > width as usize {
        keys.remove(0);
    }
    let mut spans = vec![Span::raw(" ")];
    for (k, v) in keys {
        spans.push(Span::styled(k.to_string(), Style::new().fg(ACCENT)));
        spans.push(Span::styled(format!(" {v}  "), Style::new().fg(DIM)));
    }
    Line::from(spans)
}

/// A scrollbar on the right border of a panel, the same in track, monitor and
/// git-graph. It takes the border's color (cyan when the panel is focused) and
/// is drawn only when the content doesn't fit.
fn draw_scroll(
    f: &mut Frame,
    panel: Rect,
    focused: bool,
    offset: usize,
    visible: usize,
    total: usize,
) {
    if total <= visible || panel.height < 3 {
        return;
    }
    let style = Style::new().fg(if focused { ACCENT } else { DIM });
    let mut state = ScrollbarState::new(total - visible)
        .position(offset)
        .viewport_content_length(visible);
    f.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .thumb_style(style)
            .track_style(style),
        panel.inner(Margin {
            vertical: 1,
            horizontal: 0,
        }),
        &mut state,
    );
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    let line = if let Some(msg) = &app.message {
        Line::styled(format!(" {msg}"), Style::new().fg(YELLOW))
    } else if app.time_machine() {
        // The same words as track's and git-graph's footers.
        footer_hints(
            &[
                ("j/k", "down/up"),
                ("g/G", "top/bottom"),
                ("/", "search"),
                ("n/N", "next/prev"),
                ("&", "filter"),
                ("J/K", "older/newer"),
                ("esc", "back"),
                ("?", "help"),
                ("q", "quit"),
            ],
            area.width,
        )
    } else {
        footer_hints(
            &[
                ("j/k", "down/up"),
                ("g/G", "top/bottom"),
                ("/", "search"),
                ("n/N", "next/prev"),
                ("&", "filter"),
                ("space", "time machine"),
                ("s", if app.suspended { "resume" } else { "suspend" }),
                ("?", "help"),
                ("q", "quit"),
            ],
            area.width,
        )
    };
    f.render_widget(line, area);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width.saturating_sub(2));
    let h = h.min(area.height.saturating_sub(2));
    Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    )
}

fn draw_help(f: &mut Frame, app: &mut App) {
    // The same sections and wording as track's and git-graph's help.
    let rows: &[(&str, &str)] = &[
        ("Navigation", ""),
        ("j/k ↓/↑", "down / up"),
        ("ctrl-d/u", "half page down / up"),
        ("PgDn/PgUp, ctrl-f/b", "page down / up"),
        ("g/G", "top / bottom"),
        ("h/l ←/→", "left / right 4 columns (when not wrapping)"),
        ("H/L", "left / right half a page (when not wrapping)"),
        ("home/end", "line start / end (when not wrapping)"),
        (":", "go to line number"),
        ("Search & filter", ""),
        ("/", "search (regex, smart case)"),
        ("n/N", "next / previous match"),
        ("&", "add a filter: show only matching lines"),
        ("& !pattern", "add a filter: hide matching lines"),
        ("& enter (empty)", "remove all filters"),
        (
            "esc",
            "hide highlights, back to live view, remove the last filter",
        ),
        ("Time machine", ""),
        ("space", "toggle time machine"),
        ("J/K", "older / newer result"),
        ("</>", "oldest / newest result"),
        ("esc", "back to the live view"),
        ("Input box", ""),
        ("←/→ home/end ctrl-a/e", "move the cursor"),
        ("ctrl-u / ctrl-w", "delete to start / previous word"),
        ("↑/↓", "history"),
        ("enter", "submit"),
        ("esc, ctrl-c", "cancel"),
        ("Mouse", ""),
        (
            "wheel",
            "scroll (ctrl: faster; over the history: older / newer result)",
        ),
        ("click", "select a result in the history"),
        ("drag", "select text; copied on release"),
        ("shift-drag", "the terminal's own selection"),
        ("General", ""),
        ("s", "suspend / resume running the command"),
        ("d", "toggle diff"),
        ("b", "toggle bell"),
        ("w", "toggle wrap"),
        ("#", "toggle line numbers"),
        ("t", "toggle title"),
        ("r", "refresh (run the command now)"),
        ("?", "help"),
        ("q, ctrl-c", "quit"),
    ];
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, v)| {
            if v.is_empty() {
                Line::styled(format!(" {k}"), Style::new().fg(ACCENT))
            } else {
                Line::from(vec![
                    Span::styled(format!("   {k:<24}"), Style::new().fg(YELLOW)),
                    Span::raw(*v),
                ])
            }
        })
        .collect();
    // The same help window as track and git-graph.
    let area = centered(f.area(), 88, lines.len() as u16 + 2);
    let max = lines
        .len()
        .saturating_sub(area.height.saturating_sub(2) as usize);
    app.help_max = max;
    app.help_scroll = app.help_scroll.min(max);
    let title = if max > 0 {
        " Help — j/k scroll, any other key closes "
    } else {
        " Help — any key to close "
    };
    clear_popup(f, area);
    f.render_widget(
        Paragraph::new(lines)
            .scroll((app.help_scroll.min(u16::MAX as usize) as u16, 0))
            .block(panel(Span::styled(title, Style::new().fg(ACCENT)), true)),
        area,
    );
}

fn format_duration(d: std::time::Duration) -> String {
    let ms = d.as_secs_f64() * 1000.0;
    if ms < 1000.0 {
        format!("{ms:.0}ms")
    } else {
        format!("{:.2}s", ms / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn a_narrow_footer_drops_the_tools_own_keys_before_back_help_and_quit() {
        // The keys a footer shows at a width
        let shown = |keys: &[(&str, &str)], width: u16| -> Vec<String> {
            let line = footer_hints(keys, width);
            line.spans
                .iter()
                .skip(1)
                .step_by(2)
                .map(|s| s.content.to_string())
                .collect()
        };
        // git-graph's whole file, 145 columns wide
        let whole = [
            ("j/k", "down/up"),
            ("g/G", "top/bottom"),
            ("/", "search"),
            ("n/N", "next/prev"),
            (":", "go to line"),
            ("d", "changes"),
            ("f", "diff"),
            ("z", "zen"),
            ("#", "numbers"),
            ("tab", "next file"),
            ("esc", "back"),
            ("?", "help"),
            ("q", "quit"),
        ];
        assert_eq!(shown(&whole, 145).len(), whole.len());
        // Half a 252-column window: the tool's own keys go first, from the end
        for width in [124, 127] {
            let keys = [
                "j/k", "g/G", "/", "n/N", ":", "d", "f", "z", "esc", "?", "q",
            ];
            assert_eq!(shown(&whole, width), keys);
        }
        // Then search and movement; back, help and quit last, in that order
        assert_eq!(shown(&whole, 60), ["j/k", "g/G", "esc", "?", "q"]);
        assert_eq!(shown(&whole, 25), ["esc", "?", "q"]);
        assert_eq!(shown(&whole, 24), ["?", "q"]);
        assert_eq!(shown(&whole, 14), ["q"]);
        assert!(shown(&whole, 6).is_empty());
        // Without esc back, help and quit stay the longest
        let plain = [
            ("j/k", "down/up"),
            ("g/G", "top/bottom"),
            ("/", "search"),
            ("n/N", "next/prev"),
            ("&", "filter"),
            ("w", "wrap"),
            ("?", "help"),
            ("q", "quit"),
        ];
        assert_eq!(shown(&plain, 60), ["j/k", "g/G", "/", "?", "q"]);
        // Without help, back and quit do
        let clean = [
            ("j/k", "down/up"),
            ("/", "search"),
            ("n/N", "next/prev"),
            ("space", "select"),
            ("a", "all"),
            ("enter", "remove"),
            ("esc", "back"),
            ("q", "quit"),
        ];
        assert_eq!(shown(&clean, 60), ["j/k", "/", "n/N", "esc", "q"]);
        // A footer of quit alone, as long as it fits
        assert_eq!(shown(&[("q", "quit")], 7), ["q"]);
        assert!(shown(&[("q", "quit")], 6).is_empty());
    }

    #[test]
    fn popup_over_cjk_keeps_its_left_border() {
        let mut term = Terminal::new(TestBackend::new(12, 3)).unwrap();
        term.draw(|f| {
            // Double-width characters at columns 0, 2, 4, …
            f.render_widget(Line::raw("中文中文中文"), f.area());
            // The popup's left edge (column 3) covers the right half of 文 (2–3)
            let area = Rect::new(3, 0, 5, 3);
            clear_popup(f, area);
            f.render_widget(Block::bordered(), area);
        })
        .unwrap();
        // What the terminal shows: the half-covered character is gone, the border is drawn
        let shown = term.backend().buffer();
        assert_eq!(shown[(0, 0)].symbol(), "中");
        assert_eq!(shown[(2, 0)].symbol(), " ");
        assert_eq!(shown[(3, 0)].symbol(), "┌");
        assert_eq!(shown[(3, 1)].symbol(), "│");
    }
}
