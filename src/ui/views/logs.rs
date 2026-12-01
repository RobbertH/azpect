//! Logs view: scrollable table of recent log lines for the selected resource,
//! with an errors-only toggle, a wrap toggle, and the same `1/7` window
//! control as the detail view.

use chrono::Offset;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, Wrap};
use ratatui::Frame;

use crate::azure::logs::{LogLevel, LogLine};
use crate::azure::metrics::TimeRange;
use crate::azure::resources::ResourceKind;
use crate::ui::events::Action;
use crate::ui::pager::find_matches;
#[cfg(test)]
use crate::ui::state::View;
use crate::ui::state::{AppState, LineAnchor};
use crate::ui::theme::Theme;

// The main footer is assembled in [`footer_line_for`] so the active window's
// `0`/`1`/`7` token lights up; only the search-mode variant stays a constant.
const FOOTER_HINT_SEARCH: &str =
    "type to search  Enter search loaded rows  Ctrl-s query the server  Esc cancel";
const HALF_PAGE: usize = 10;
const H_SCROLL_STEP: usize = 8;
/// Minimum visible characters that should remain on the longest line at the
/// rightmost scroll position. Conservative lower bound on the message column's
/// actual width — the layout uses `Constraint::Min(20)` for that column.
const H_SCROLL_MIN_VISIBLE: usize = 20;
const TIME_COL: u16 = 19;
const LVL_COL: u16 = 5;
const SOURCE_COL: u16 = 32;
const COLUMN_SPACING: u16 = 2;
/// Column constraints shared by the Table and the wrap-width math in
/// [`render_table`] — the two must stay identical, or the declared row
/// heights drift from the cells the Table actually draws.
const COLUMN_CONSTRAINTS: [Constraint; 4] = [
    Constraint::Length(TIME_COL),
    Constraint::Length(LVL_COL),
    Constraint::Length(SOURCE_COL),
    Constraint::Min(20),
];

pub fn render(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let selected = state.selected_resource();

    // A source tab-bar gets its own row, but only when there's more than one
    // source to choose between — a single-source buffer (or none yet) has
    // nothing to cycle, so the row would just be noise.
    let sources = selected
        .map(|r| distinct_sources(state, &r.id))
        .unwrap_or_default();
    let show_tabs = sources.len() >= 2;

    let layout = if show_tabs {
        Layout::vertical([
            Constraint::Length(1), // header
            Constraint::Length(1), // source tabs
            Constraint::Min(0),    // body
            Constraint::Length(1), // footer
        ])
        .split(area)
    } else {
        Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area)
    };
    let header_area = layout[0];
    let tabs_area = if show_tabs { Some(layout[1]) } else { None };
    let body_chunk = if show_tabs { layout[2] } else { layout[1] };
    let footer_chunk = if show_tabs { layout[3] } else { layout[2] };

    // Header
    let mut header_spans = vec![Span::styled(
        " logs ",
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    )];
    if let Some(r) = selected {
        header_spans.push(Span::styled(&r.name, Style::default().fg(theme.fg)));
        header_spans.push(Span::styled(
            format!(" ({}) ", r.kind.short_tag()),
            Style::default().fg(theme.muted),
        ));
        let live = live_tail_active(state);
        if live {
            use crate::azure::container_app_live_logs::LiveStatus;
            let (text, color) = match state.logs.live_status.as_ref() {
                Some(LiveStatus::Streaming { streams: 1 }) => {
                    ("· ● LIVE ".to_string(), theme.healthy)
                }
                Some(LiveStatus::Streaming { streams }) => {
                    (format!("· ● LIVE ({streams} streams) "), theme.healthy)
                }
                Some(LiveStatus::Waiting(why)) => (format!("· ○ LIVE — {why} "), theme.muted),
                Some(LiveStatus::Failed(_)) => {
                    ("· ○ LIVE — reconnecting… ".to_string(), theme.degraded)
                }
                Some(LiveStatus::Connecting) | None => {
                    ("· ○ LIVE — connecting… ".to_string(), theme.muted)
                }
            };
            header_spans.push(Span::styled(
                text,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ));
        } else {
            header_spans.push(Span::styled(
                format!("· {} ", state.logs.range.label()),
                Style::default().fg(theme.muted),
            ));
        }
        // Fetch-in-flight indicator, worded like the API list's and placed ahead
        // of the other chips so a long header never clips it: only when
        // rows are already showing (otherwise the body's "Loading logs…"
        // conveys it). After a scope change those rows are the previous
        // scope's, kept up until the new page lands — say so, since the
        // filter chips beside this already describe the *new* scope.
        if state.logs.loading
            && state
                .logs
                .by_resource
                .get(&r.id)
                .is_some_and(|lines| !lines.is_empty())
        {
            let label = if state.logs.stale {
                "· updating… showing previous rows "
            } else {
                "· updating… "
            };
            header_spans.push(Span::styled(label, Style::default().fg(theme.accent)));
        }
        // Buffer status: row count, plus a hint about whether more older rows
        // are reachable. Lets the user see why G stops where it does, and
        // confirms when scroll-to-load has actually pulled fresh pages in.
        let cached = state
            .logs
            .by_resource
            .get(&r.id)
            .map(|v| v.len())
            .unwrap_or(0);
        if cached > 0 {
            let more = state
                .logs
                .more_available
                .get(&r.id)
                .copied()
                .unwrap_or(false);
            header_spans.push(Span::styled(
                format!("· {cached} rows "),
                Style::default().fg(theme.muted),
            ));
            if live {
                // No pagination: the stream only ever grows at the top.
            } else if state.logs.loading_more {
                header_spans.push(Span::styled(
                    "· loading more… ",
                    Style::default().fg(theme.muted),
                ));
            } else if more {
                header_spans.push(Span::styled(
                    "· more on ↓ ",
                    Style::default().fg(theme.muted),
                ));
            } else {
                header_spans.push(Span::styled(
                    "· window complete ",
                    Style::default().fg(theme.muted),
                ));
            }
        }
        if state.logs.errors_only && !live {
            header_spans.push(Span::styled(
                "· filter: errors only ✓ ",
                Style::default().fg(theme.degraded),
            ));
        }
        if state.logs.hide_health && !live {
            header_spans.push(Span::styled(
                "· filter: health probes hidden ✓ ",
                Style::default().fg(theme.degraded),
            ));
        }
        // Context jump: an unfiltered window centered on one error's timestamp.
        // Signal it (and the centering anchor) so the user knows why this isn't
        // the full trailing buffer and why scroll-to-load is bounded here.
        if let Some(ts) = state.logs.context_around {
            let stamp = ts
                .with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string();
            header_spans.push(Span::styled(
                format!("· context @ {stamp} ✓ "),
                Style::default().fg(theme.accent),
            ));
        }
        // Background fetch-and-seek chips. Both run across multiple chained
        // fetches, so the user needs to see that rows are still streaming in
        // and that Esc aborts the seek.
        if state.logs.error_hunt {
            header_spans.push(Span::styled(
                "· fetching… searching for next error (Esc cancels) ",
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ));
        } else if let Some(anchor) = &state.logs.pending_anchor {
            if state.logs.loading || state.logs.loading_more {
                let stamp = anchor
                    .ts
                    .with_timezone(&chrono::Local)
                    .format("%H:%M:%S")
                    .to_string();
                header_spans.push(Span::styled(
                    format!("· fetching rows to reach {stamp}… (Esc cancels) "),
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                ));
            }
        }
        // Active source is normally shown by the dedicated tab-bar row; only
        // fall back to a header chip when that row is suppressed (≤1 source).
        if !show_tabs {
            if let Some(src) = state.logs.source_filter.as_deref() {
                header_spans.push(Span::styled(
                    format!("· source: {src} "),
                    Style::default().fg(theme.accent),
                ));
            }
        }
        if let Some(term) = state.logs.server_query.as_deref() {
            // Loud on purpose: the buffer is a filtered slice, not the feed.
            header_spans.push(Span::styled(
                format!("· server filter: \"{term}\" (Esc clears) "),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if state.logs.search_active || !state.logs.search_input.value().is_empty() {
            header_spans.push(Span::styled(
                format!("· /{} ", state.logs.search_input.value()),
                Style::default().fg(theme.fg),
            ));
        }
        if let Some(anchor) = state.logs.visual_anchor {
            // Inclusive span between the anchor and the live cursor.
            let n = anchor.abs_diff(state.logs.scroll) + 1;
            header_spans.push(Span::styled(
                format!("· VISUAL {n} lines "),
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD),
            ));
        }
    } else {
        header_spans.push(Span::styled(
            "(no selection)",
            Style::default().fg(theme.muted),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(header_spans)), header_area);

    if let Some(ta) = tabs_area {
        render_source_tabs(
            frame,
            ta,
            &sources,
            state.logs.source_filter.as_deref(),
            theme,
        );
    }

    let title = if state.logs.search_active {
        " recent (search) "
    } else {
        " recent "
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border))
        .title(Span::styled(title, Style::default().fg(theme.fg)));
    let inner = block.inner(body_chunk);
    frame.render_widget(block, body_chunk);

    // When the search input has focus, peel a single row off the top of the
    // bordered area for the live query — the table renders below it. The box
    // disappears on Esc/Enter; the committed query stays in the header chip.
    let (search_area, body) = if state.logs.search_active {
        let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(inner);
        (Some(parts[0]), parts[1])
    } else {
        (None, inner)
    };
    if let Some(sa) = search_area {
        let p = Paragraph::new(Line::from(vec![
            Span::styled("/", Style::default().fg(theme.accent)),
            Span::styled(
                state.logs.search_input.value().to_string(),
                Style::default().fg(theme.fg),
            ),
            Span::styled("█", Style::default().fg(theme.accent)),
        ]));
        frame.render_widget(p, sa);
    }

    let footer = footer_line_for(state, theme);

    let Some(resource) = selected else {
        center_message(frame, body, "no resource selected.", theme.muted);
        render_footer(frame, footer_chunk, &footer);
        return;
    };

    if !crate::azure::logs::supports_logs(resource.kind) {
        let msg = format!(
            "Logs are not supported for {} in v1.",
            resource.kind.short_tag()
        );
        center_message(frame, body, &msg, theme.muted);
        render_footer(frame, footer_chunk, &footer);
        return;
    }

    let lines = state.logs.by_resource.get(&resource.id);

    let live = live_tail_active(state);
    if state.logs.loading && lines.map(|l| l.is_empty()).unwrap_or(true) {
        let msg = if live {
            "Connecting to live log stream…"
        } else {
            "Loading logs…"
        };
        center_message(frame, body, msg, theme.muted);
        render_footer(frame, footer_chunk, &footer);
        return;
    }

    if let Some(err) = state.logs.last_error.as_deref() {
        if lines.map(|l| l.is_empty()).unwrap_or(true) {
            let msg = friendly_log_error(err);
            render_error_message(frame, body, &msg, theme.degraded);
            render_footer(frame, footer_chunk, &footer);
            return;
        }
    }

    if lines.map(|v| v.is_empty()).unwrap_or(true) {
        let msg = if live {
            "live tail: waiting for log lines…"
        } else {
            "no log lines in window."
        };
        center_message(frame, body, msg, theme.muted);
        render_footer(frame, footer_chunk, &footer);
        return;
    }

    // The table renders the source-filtered view of the cache; an active
    // filter that matches nothing gets its own message (distinct from "the
    // window is empty") so the user knows `s` is what hid the rows.
    let visible = state.visible_log_lines(&resource.id);
    if visible.is_empty() {
        let src = state.logs.source_filter.as_deref().unwrap_or_default();
        let msg = format!("no cached lines from source '{src}' — press s to cycle.");
        center_message(frame, body, &msg, theme.muted);
        render_footer(frame, footer_chunk, &footer);
        return;
    }

    render_table(frame, body, &visible, state, theme);
    render_footer(frame, footer_chunk, &footer);
}

/// The footer for the current mode: the search-capture hint while `/` has
/// focus, otherwise the full keymap with the active `0`/`1`/`7` window token
/// highlighted (the bar doubles as the window readout).
fn footer_line_for(state: &AppState, theme: &Theme) -> Line<'static> {
    if state.logs.search_active {
        return Line::from(Span::styled(
            FOOTER_HINT_SEARCH,
            Style::default().fg(theme.muted),
        ));
    }
    let mut segments: Vec<(String, bool)> = vec![(
        "j/k scroll  h/l ← →  Enter detail  / search  Ctrl-s search server-side  n/N next/prev match  y yank  V select  e errors-only (off→context)  H hide /health  t live tail  Tab source  s shell  w wrap  r refresh"
            .to_string(),
        false,
    )];
    segments.extend(super::window_rung_segments(
        state.logs.range.label(),
        super::WINDOW_RUNGS,
        None,
    ));
    segments.push(("Esc back".to_string(), false));
    super::footer_line(theme, &segments)
}

fn render_footer(frame: &mut Frame, area: Rect, line: &Line<'static>) {
    frame.render_widget(Paragraph::new(line.clone()), area);
}

/// One-row source tab-bar: `source: [all] auth · console …  (Tab)`. The active
/// tab (the current `source_filter`, or `all` when unfiltered) is highlighted;
/// the rest are muted. Makes it obvious that `Tab` cycles a filter — the prompt
/// behind moving source-cycling off `s` onto a visible control.
fn render_source_tabs(
    frame: &mut Frame,
    area: Rect,
    sources: &[String],
    active: Option<&str>,
    theme: &Theme,
) {
    let active_style = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let idle_style = Style::default().fg(theme.muted);
    let tab = |label: &str, selected: bool| {
        Span::styled(
            label.to_string(),
            if selected { active_style } else { idle_style },
        )
    };

    let mut spans = vec![Span::styled("source ", Style::default().fg(theme.muted))];
    spans.push(tab("all", active.is_none()));
    for s in sources {
        spans.push(Span::styled(" · ", Style::default().fg(theme.border)));
        spans.push(tab(s, active == Some(s.as_str())));
    }
    spans.push(Span::styled(
        "   (Tab to cycle)",
        Style::default().fg(theme.muted),
    ));
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn render_table(
    frame: &mut Frame,
    area: Rect,
    lines: &[&LogLine],
    state: &AppState,
    theme: &Theme,
) {
    let wrap = state.logs.wrap;
    let cursor = state.logs.scroll.min(lines.len().saturating_sub(1));
    // Visual-line selection span (inclusive), if `V` is active. Every row in it
    // gets the selection highlight so the user sees exactly what `y` will copy.
    let visual = state.logs.visual_anchor.map(|a| {
        let a = a.min(lines.len().saturating_sub(1));
        (a.min(cursor), a.max(cursor))
    });
    let query = state.logs.search_input.value();
    let hi_style = Style::default()
        .bg(theme.favorite)
        .fg(Color::Black)
        .add_modifier(Modifier::BOLD);

    let (gutter, area) =
        crate::ui::rows::split_gutter(area, lines.len(), state.config.line_numbers);
    // Header is rendered above the data rows by the Table widget, so the
    // available data rows occupy `area.height - 1` cells of vertical space.
    let data_height = (area.height as usize).saturating_sub(1).max(1);

    // Wrap widths must match the column cells the Table below actually lays
    // out. Under ~82 total columns the layout solver shrinks the columns past
    // their constraints, so assuming a fixed `SOURCE_COL` / a `width - 62`
    // message floor over-states the cell widths: declared row heights come
    // out too small, wrapped tails get clipped, and the which-rows-fit
    // bookkeeping (`visible_range`) disagrees with what's drawn. Run the same
    // layout the Table runs (same constraints, spacing, and its default
    // `Flex::Start`) and measure the resulting rects instead.
    let [_time_col, _lvl_col, source_col, msg_col] = Layout::horizontal(COLUMN_CONSTRAINTS)
        .spacing(COLUMN_SPACING)
        .flex(Flex::Start)
        .areas(Rect::new(0, 0, area.width, 1));
    let source_w = source_col.width as usize;
    let msg_w = msg_col.width as usize;

    // Pick the slice of rows to render under the edge-scroll policy: the window
    // stays put at the persisted `view_top` and only moves once the cursor
    // crosses an edge. `start` is the reconciled top — write it back for the
    // next frame (render is the only place that knows the viewport height).
    //
    // A one-shot center request (set after an anchor resolves) overrides the
    // persisted top this frame so the kept line lands mid-viewport with context
    // above and below, rather than pinned to an edge by the usual edge-scroll.
    let requested_top = if state.logs.center_pending.replace(false) {
        cursor.saturating_sub(data_height / 2)
    } else {
        state.logs.view_top.get()
    };
    let (start, end) = visible_range(
        lines,
        requested_top,
        cursor,
        data_height,
        wrap,
        source_w,
        msg_w,
    );
    state.logs.view_top.set(start);

    // Height of each drawn row, so the line numbers can follow wrapped rows.
    let mut row_heights: Vec<u16> = Vec::with_capacity(end - start + 1);
    let rows: Vec<Row> = lines[start..=end]
        .iter()
        .enumerate()
        .map(|(off, l)| {
            let i = start + off;
            let selected = i == cursor || visual.is_some_and(|(lo, hi)| i >= lo && i <= hi);
            let ts =
                l.ts.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S")
                    .to_string();
            let (lvl_text, lvl_color) = level_cell(l, theme);
            // Horizontal scroll is non-wrap-only and applies *only* to the
            // message column. Source values are short (usually a table /
            // signal name) and the column is fixed-width 32, so scrolling
            // it would just hide useful information behind a `…`.
            let h = if wrap { 0 } else { state.logs.h_offset };
            let message_view = apply_h_offset(&l.message, h);
            let (source_text, source_lines) =
                cell_text(&l.source, query, source_w, wrap, theme.accent, hi_style);
            let (message_text, message_lines) =
                cell_text(&message_view, query, msg_w, wrap, theme.fg, hi_style);
            let row_h = source_lines.max(message_lines).max(1) as u16;
            row_heights.push(row_h);

            let row = Row::new(vec![
                Cell::from(Span::styled(ts, Style::default().fg(theme.muted))),
                Cell::from(Span::styled(lvl_text, Style::default().fg(lvl_color))),
                Cell::from(source_text),
                Cell::from(message_text),
            ])
            .height(row_h);

            if selected {
                row.style(theme.selection())
            } else {
                row
            }
        })
        .collect();

    let time_header = format!("time ({})", local_tz_label());
    let table = Table::new(rows, COLUMN_CONSTRAINTS)
        .header(
            Row::new(vec![
                time_header,
                "lvl".to_string(),
                "source".to_string(),
                "message".to_string(),
            ])
            .style(
                Style::default()
                    .fg(theme.muted)
                    .add_modifier(Modifier::BOLD),
            ),
        )
        .column_spacing(COLUMN_SPACING);
    frame.render_widget(table, area);
    // One header row, then the rows at their (possibly wrapped) heights.
    let mut y = area.y + 1;
    for (off, h) in row_heights.into_iter().enumerate() {
        let i = start + off;
        crate::ui::rows::paint_number(frame, gutter, y, i, i == cursor, theme);
        y = y.saturating_add(h);
    }
}

/// Character count of the longest cached message for the currently-selected
/// resource, used to cap horizontal scrolling. Returns 0 when nothing is
/// loaded, which collapses the right-scroll cap so `l` becomes a no-op.
fn longest_message_chars(state: &AppState) -> usize {
    state
        .selected_resource()
        .and_then(|r| state.logs.by_resource.get(&r.id))
        .map(|lines| {
            lines
                .iter()
                .map(|l| l.message.chars().count())
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0)
}

/// Char-aware horizontal scroll: drop the first `offset` characters and
/// prepend a `…` marker so the user can tell content has been scrolled past.
/// When `offset == 0` returns the original string verbatim. Handles UTF-8
/// safely by stepping in `char_indices` — slicing by byte index would panic
/// mid-codepoint.
fn apply_h_offset(value: &str, offset: usize) -> String {
    if offset == 0 {
        return value.to_string();
    }
    let mut iter = value.char_indices();
    if let Some((byte_idx, _)) = iter.nth(offset) {
        let mut out = String::with_capacity(value.len() - byte_idx + 3);
        out.push('\u{2026}');
        out.push_str(&value[byte_idx..]);
        out
    } else {
        // Offset past the end of the string — show the marker alone so the
        // user knows the row exists but is fully scrolled off.
        "\u{2026}".to_string()
    }
}

/// Build a cell's text content. In wrap mode the value is split into multiple
/// lines at the given character width; otherwise it is returned as a single
/// line and ratatui will truncate to fit the column.
///
/// When `query` is non-empty, every case-insensitive occurrence is rendered
/// with `hi_style` so live search reads instantly across the visible window.
fn cell_text(
    value: &str,
    query: &str,
    width: usize,
    wrap: bool,
    color: Color,
    hi_style: Style,
) -> (Text<'static>, usize) {
    let base_style = Style::default().fg(color);
    let matches = find_matches(value, query);

    if !wrap || width == 0 {
        let spans = build_spans(value, &matches, base_style, hi_style);
        return (Text::from(Line::from(spans)), 1);
    }
    let lines = wrap_highlighted(value, &matches, width, base_style, hi_style);
    let count = lines.len().max(1);
    (Text::from(lines), count)
}

/// Non-wrap path: turn `value` into a flat row of styled spans where each
/// match range carries `hi_style`.
fn build_spans(
    value: &str,
    matches: &[(usize, usize)],
    base_style: Style,
    hi_style: Style,
) -> Vec<Span<'static>> {
    if matches.is_empty() {
        return vec![Span::styled(value.to_string(), base_style)];
    }
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut pos = 0;
    for &(start, end) in matches {
        if start > pos {
            out.push(Span::styled(value[pos..start].to_string(), base_style));
        }
        out.push(Span::styled(value[start..end].to_string(), hi_style));
        pos = end;
    }
    if pos < value.len() {
        out.push(Span::styled(value[pos..].to_string(), base_style));
    }
    out
}

/// Wrap-mode path. Walks the string char by char, tagging each char as match
/// or non-match, then chunks into lines of `width` characters and collapses
/// adjacent same-style chars into a single span per line.
fn wrap_highlighted(
    value: &str,
    matches: &[(usize, usize)],
    width: usize,
    base_style: Style,
    hi_style: Style,
) -> Vec<Line<'static>> {
    if width == 0 {
        return vec![Line::from(build_spans(
            value, matches, base_style, hi_style,
        ))];
    }
    let tokens: Vec<(char, bool)> = char_tokens(value, matches);
    if tokens.is_empty() {
        return vec![Line::from(String::new())];
    }
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(tokens.len().div_ceil(width));
    let mut i = 0;
    while i < tokens.len() {
        let end = (i + width).min(tokens.len());
        let chunk = &tokens[i..end];
        lines.push(Line::from(spans_from_tokens(chunk, base_style, hi_style)));
        i = end;
    }
    lines
}

/// Pair each char of `value` with a boolean indicating whether that char
/// position falls inside any of the (byte-indexed) `matches` ranges.
fn char_tokens(value: &str, matches: &[(usize, usize)]) -> Vec<(char, bool)> {
    let mut out: Vec<(char, bool)> = Vec::with_capacity(value.len());
    let mut iter = matches.iter().copied().peekable();
    let mut cur = iter.next();
    for (byte_pos, ch) in value.char_indices() {
        // Advance past any ranges we've already exited.
        while let Some((_s, e)) = cur {
            if byte_pos >= e {
                cur = iter.next();
            } else {
                break;
            }
        }
        let in_match = matches!(cur, Some((s, e)) if byte_pos >= s && byte_pos < e);
        out.push((ch, in_match));
    }
    out
}

fn spans_from_tokens(
    chunk: &[(char, bool)],
    base_style: Style,
    hi_style: Style,
) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut buf_match = chunk[0].1;
    for &(ch, m) in chunk {
        if m != buf_match {
            spans.push(Span::styled(
                std::mem::take(&mut buf),
                if buf_match { hi_style } else { base_style },
            ));
            buf_match = m;
        }
        buf.push(ch);
    }
    if !buf.is_empty() {
        spans.push(Span::styled(
            buf,
            if buf_match { hi_style } else { base_style },
        ));
    }
    spans
}

/// Hard-wrap on character boundaries. Logs commonly contain long unbroken
/// identifiers (request ids, URLs), so word-wrapping would leave huge ragged
/// edges; chunked char-wrap keeps the column dense.
fn wrap_chars(s: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![s.to_string()];
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return vec![String::new()];
    }
    let mut out = Vec::with_capacity(chars.len().div_ceil(width));
    let mut i = 0;
    while i < chars.len() {
        let end = (i + width).min(chars.len());
        out.push(chars[i..end].iter().collect());
        i = end;
    }
    out
}

/// Height (in terminal rows) a single log line will occupy.
fn line_height(l: &LogLine, wrap: bool, source_w: usize, msg_w: usize) -> usize {
    if !wrap {
        return 1;
    }
    let s = wrap_chars(&l.source, source_w).len().max(1);
    let m = wrap_chars(&l.message, msg_w).len().max(1);
    s.max(m)
}

/// Choose the `[start, end]` index range of log lines to render under an
/// **edge-scroll** policy: the viewport stays anchored at `view_top` while the
/// cursor moves freely inside it, and only scrolls once the cursor would fall
/// off an edge — down so the cursor lands on the last visible row, up so it
/// lands on the first. `start` is the reconciled viewport top; the caller
/// persists it for the next frame. Rows can exceed one cell in wrap mode, so
/// "fits" is measured in accumulated cell heights, not row counts.
fn visible_range(
    lines: &[&LogLine],
    view_top: usize,
    cursor: usize,
    data_height: usize,
    wrap: bool,
    source_w: usize,
    msg_w: usize,
) -> (usize, usize) {
    if lines.is_empty() {
        return (0, 0);
    }
    let last = lines.len() - 1;
    let cursor = cursor.min(last);
    // Highest top that still keeps the last row pinned to the viewport bottom.
    // Clamping `view_top` to it stops the window from drifting past the end
    // (and collapses to 0 when the whole buffer fits), so we never render
    // wasted blank space above or below — e.g. after the buffer shrinks under a
    // stale top.
    let max_top = backward_start(lines, last, data_height, wrap, source_w, msg_w);
    let top = view_top.min(max_top);

    if cursor < top {
        // Cursor crossed the top edge → scroll up so it sits on the first row.
        let start = cursor;
        (
            start,
            forward_end(lines, start, data_height, wrap, source_w, msg_w),
        )
    } else {
        let end = forward_end(lines, top, data_height, wrap, source_w, msg_w);
        if cursor > end {
            // Cursor crossed the bottom edge → scroll down so it sits on the
            // last row.
            (
                backward_start(lines, cursor, data_height, wrap, source_w, msg_w),
                cursor,
            )
        } else {
            // Cursor already inside the window → leave it exactly where it is.
            (top, end)
        }
    }
}

/// Walk forward from `top`, accumulating row heights until the viewport is
/// full, returning the last row that fits (at minimum `top` itself).
fn forward_end(
    lines: &[&LogLine],
    top: usize,
    data_height: usize,
    wrap: bool,
    source_w: usize,
    msg_w: usize,
) -> usize {
    let mut used = line_height(lines[top], wrap, source_w, msg_w);
    let mut end = top;
    while end + 1 < lines.len() {
        let h = line_height(lines[end + 1], wrap, source_w, msg_w);
        if used + h > data_height {
            break;
        }
        used += h;
        end += 1;
    }
    end
}

/// Walk backward from `bottom` so that `bottom` is the last visible row,
/// returning the resulting viewport top.
fn backward_start(
    lines: &[&LogLine],
    bottom: usize,
    data_height: usize,
    wrap: bool,
    source_w: usize,
    msg_w: usize,
) -> usize {
    let mut used = line_height(lines[bottom], wrap, source_w, msg_w);
    let mut start = bottom;
    while start > 0 {
        let h = line_height(lines[start - 1], wrap, source_w, msg_w);
        if used + h > data_height {
            break;
        }
        used += h;
        start -= 1;
    }
    start
}

/// Best-effort IANA timezone name (e.g. `Europe/Brussels`) for the header.
///
/// Falls back through `$TZ`, `/etc/timezone`, then a `/etc/localtime` symlink
/// resolve, and finally a `UTC±HH:MM` offset string when nothing else works.
fn local_tz_label() -> String {
    if let Ok(tz) = std::env::var("TZ") {
        let t = tz.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    if let Ok(s) = std::fs::read_to_string("/etc/timezone") {
        let s = s.trim();
        if !s.is_empty() {
            return s.to_string();
        }
    }
    if let Ok(link) = std::fs::read_link("/etc/localtime") {
        let s = link.to_string_lossy().to_string();
        if let Some(idx) = s.find("zoneinfo/") {
            return s[idx + "zoneinfo/".len()..].to_string();
        }
    }
    let secs = chrono::Local::now().offset().fix().local_minus_utc();
    let sign = if secs >= 0 { '+' } else { '-' };
    let abs = secs.unsigned_abs();
    format!("UTC{}{:02}:{:02}", sign, abs / 3600, (abs % 3600) / 60)
}

fn level_cell(line: &LogLine, theme: &Theme) -> (String, Color) {
    // For request-shaped sources (Function App `AppRequests`, APIM gateway
    // logs) the message leads with the HTTP status code; surface that in the
    // level column instead of the generic ERR/WARN/INFO.
    if line.source.eq_ignore_ascii_case("AppRequests")
        || line.source.eq_ignore_ascii_case("ApiManagementGatewayLogs")
    {
        if let Some(code) = extract_status(&line.message) {
            let color = match code {
                100..=299 => theme.healthy,
                300..=399 => theme.muted,
                400..=499 => theme.degraded,
                500..=599 => theme.critical,
                _ => theme.fg,
            };
            return (format!("{code}"), color);
        }
    }
    match line.level {
        LogLevel::Error => ("ERR".into(), theme.critical),
        LogLevel::Warn => ("WARN".into(), theme.degraded),
        LogLevel::Info => ("INFO".into(), theme.fg),
        LogLevel::Trace => ("TRC".into(), theme.muted),
    }
}

fn extract_status(msg: &str) -> Option<u16> {
    let trimmed = msg.trim_start();
    let head: String = trimmed.chars().take(3).collect();
    if head.len() == 3 && head.chars().all(|c| c.is_ascii_digit()) {
        head.parse().ok()
    } else {
        None
    }
}

fn center_message(frame: &mut Frame, area: Rect, msg: &str, color: Color) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let mid_y = area.y + area.height / 2;
    let target = Rect {
        x: area.x,
        y: mid_y,
        width: area.width,
        height: 1,
    };
    let p = Paragraph::new(Line::from(Span::styled(msg, Style::default().fg(color))))
        .alignment(ratatui::layout::Alignment::Center);
    frame.render_widget(p, target);
}

/// Render a (possibly long) error string vertically centered in `area`, with
/// word wrapping so the user can read past the right margin.
fn render_error_message(frame: &mut Frame, area: Rect, msg: &str, color: Color) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    // Estimate wrapped line count from char width. Over-counts on ASCII-heavy
    // text (which is fine — we just take a slightly taller block). Leaves a
    // ~25% horizontal margin so the text doesn't run flush to the borders.
    let usable_width = area.width.saturating_sub(area.width / 8).max(20) as usize;
    let est_lines = msg.chars().count().div_ceil(usable_width).max(1);
    let block_h = (est_lines as u16).min(area.height);
    let top_pad = (area.height.saturating_sub(block_h)) / 2;
    let target = Rect {
        x: area.x,
        y: area.y + top_pad,
        width: area.width,
        height: block_h,
    };
    let p = Paragraph::new(msg.to_string())
        .style(Style::default().fg(color))
        .alignment(ratatui::layout::Alignment::Center)
        .wrap(Wrap { trim: false });
    frame.render_widget(p, target);
}

/// Turn a raw Azure / Log Analytics error string into something readable.
///
/// The transport prefixes errors like `azure api error 400: { ...JSON... }`.
/// Log Analytics nests its real diagnostic inside an `innererror` chain whose
/// deepest entry names the actual problem (missing column, malformed timespan,
/// etc.) — so we walk the chain and surface the deepest message rather than
/// the generic outer one. Also folds the well-known "no diagnostic settings"
/// variants into a single actionable hint.
pub fn friendly_log_error(raw: &str) -> String {
    let body = raw.trim();
    let lowered = body.to_lowercase();

    // SEM0529 is "union: must have at least one operand that can be evaluated
    // successfully when running with 'Fuzzy' mode" — i.e. every table in the
    // fuzzy union failed to resolve. For our resource-centric queries that
    // means the workspace has no rows from any of the expected tables, which
    // is functionally identical to "diagnostic settings aren't forwarding
    // anything here yet."
    let no_destination = lowered.contains("nologdestination")
        || lowered.contains("no log destination")
        || lowered.contains("pathnotfounderror")
        || lowered.contains("workspace not found")
        || lowered.contains("diagnostic settings")
        || lowered.contains("sem0529");

    if no_destination {
        return "No diagnostic settings configured for this resource. \
                Forward logs to a Log Analytics workspace to see them here."
            .to_string();
    }

    if let Some(start) = body.find('{') {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&body[start..]) {
            if let Some(err) = v.get("error") {
                let (message, code) = deepest_error(err);
                if let Some(message) = message {
                    return match code {
                        Some(c) => format!("{message} ({c})"),
                        None => message,
                    };
                }
            }
        }
    }

    body.to_string()
}

/// Walk the `innererror` chain and return the deepest available
/// `(message, code)`. Falls back to the outer level if no inner entry has
/// a message.
fn deepest_error(err: &serde_json::Value) -> (Option<String>, Option<String>) {
    let mut current = err;
    let mut best_message = current
        .get("message")
        .and_then(|m| m.as_str())
        .map(str::to_owned);
    let mut best_code = current
        .get("code")
        .and_then(|c| c.as_str())
        .map(str::to_owned);
    while let Some(inner) = current
        .get("innererror")
        .or_else(|| current.get("innerError"))
    {
        if let Some(msg) = inner.get("message").and_then(|m| m.as_str()) {
            best_message = Some(msg.to_string());
        }
        if let Some(code) = inner.get("code").and_then(|c| c.as_str()) {
            best_code = Some(code.to_string());
        }
        current = inner;
    }
    (best_message, best_code)
}

pub fn handle(action: Action, state: &mut AppState) -> bool {
    // Navigation bounds run over the *visible* lines — the source-filtered
    // view of the cache — since that's what `logs.scroll` indexes into.
    let lines_len = state
        .selected_resource()
        .map(|r| state.visible_log_lines(&r.id).len())
        .unwrap_or(0);

    // `Ctrl-s`: run the query server-side. Handled ahead of the search-box
    // block because it is that box's second commit key (Enter stays local).
    if action == Action::ServerSearch {
        if live_tail_active(state) {
            state.set_status("not available in live tail — t returns to history");
            return true;
        }
        state.logs.search_active = false;
        let query = state.logs.search_input.value().trim().to_string();
        if query.is_empty() {
            state.set_status("type a / search first — Ctrl-s then runs it server-side");
        } else if state.logs.server_query.as_deref() == Some(query.as_str()) {
            state.set_status("already filtered server-side — Esc clears the filter");
        } else {
            state.set_status(format!(
                "querying the server for \"{query}\" across the {} window…",
                state.logs.range.label()
            ));
            set_server_query(state, Some(query));
        }
        return true;
    }

    // Search-input focus: only a small set of actions reach this handler — the
    // raw keystrokes flow into `logs.search_input` via app.rs. Esc cancels
    // AND clears the query (matching the storage views — "Esc removes the
    // filter, period"). Enter commits and jumps to the next match.
    if state.logs.search_active {
        match action {
            Action::Back => {
                state.logs.search_active = false;
                state.logs.search_input.reset();
                return true;
            }
            Action::OpenSelected => {
                state.logs.search_active = false;
                jump_to_match(state, 1);
                return true;
            }
            // Vertical nav while typing: drive the underlying table so the user
            // can preview matches against the surrounding context.
            Action::MoveDown
            | Action::MoveUp
            | Action::HalfPageDown
            | Action::HalfPageUp
            | Action::GotoTop
            | Action::GotoBottom => {
                // fall through to the navigation arms below
            }
            _ => return false,
        }
    }

    // An in-flight error hunt or anchor chase owns Esc: cancel the background
    // fetch-and-seek instead of popping the view. Only while one is actually
    // running — otherwise `Back` falls through as usual.
    if action == Action::Back {
        if state.logs.error_hunt {
            state.logs.error_hunt = false;
            state.set_status("error search cancelled");
            return true;
        }
        if state.logs.pending_anchor.is_some() && (state.logs.loading || state.logs.loading_more) {
            state.logs.pending_anchor = None;
            state.set_status("jump cancelled");
            return true;
        }
    }

    // Visual-line mode: `Esc` cancels the selection (and is consumed here so it
    // doesn't pop the view stack), mirroring vim. Only when a selection is
    // active — otherwise `Back` must fall through to the global breadcrumb
    // handler (see `back_is_not_consumed_by_view`).
    if state.logs.visual_anchor.is_some() && action == Action::Back {
        state.logs.visual_anchor = None;
        return true;
    }

    // A server-side search narrows the whole buffer; Esc undoes it (back to
    // the unfiltered feed) before it is allowed to leave the view.
    if state.logs.server_query.is_some() && action == Action::Back {
        set_server_query(state, None);
        state.logs.search_input.reset();
        state.set_status("server filter cleared");
        return true;
    }

    match action {
        Action::ToggleLiveTail => {
            let Some(resource) = state.selected_resource().cloned() else {
                return true;
            };
            if resource.kind != ResourceKind::ContainerApp {
                state.set_status("live tail is only available for Container Apps");
                return true;
            }
            // Either direction replaces the buffer with a different feed;
            // `after_action` starts the stream or the historical fetch.
            state.logs.live = !state.logs.live;
            state.logs.stop_live_tail();
            reset_buffer_scope(state, &resource.id);
            true
        }
        // `r` in live mode reconnects: drop the stream so the forced load
        // that follows starts a fresh one.
        Action::Refresh if live_tail_active(state) => {
            state.logs.stop_live_tail();
            false
        }
        // The stream has no server-side filters or time window.
        Action::ToggleErrorsOnly
        | Action::ToggleHideHealth
        | Action::SetWindowHour
        | Action::SetWindowDay
        | Action::SetWindowWeek
            if live_tail_active(state) =>
        {
            state.set_status("not available in live tail — t returns to history");
            true
        }
        Action::ToggleVisualLine => {
            // Toggle: anchor at the current cursor, or clear if already active.
            if lines_len == 0 {
                return true;
            }
            state.logs.visual_anchor = match state.logs.visual_anchor {
                Some(_) => None,
                None => Some(state.logs.scroll.min(lines_len - 1)),
            };
            true
        }
        Action::ToggleErrorsOnly => {
            // Remember the line under the cursor so the refetch can re-select it
            // (it survives whenever it still matches the new filter).
            let anchor = state.selected_log_line().map(|l| LineAnchor::of(&l));
            let turning_on = !state.logs.errors_only;
            state.logs.errors_only = turning_on;
            // Turning the filter OFF while a line is selected is the "context
            // around this error" jump: fetch an unfiltered window centered on it
            // so the INFO lines bracketing it are actually in the buffer. Turning
            // it back ON returns to the normal newest-rows errors window.
            state.logs.context_around = if turning_on {
                None
            } else {
                anchor.as_ref().map(|a| a.ts)
            };
            state.logs.pending_anchor = anchor;
            begin_rescope(state);
            true
        }
        Action::ToggleHideHealth => {
            // Same refetch dance as errors-only, minus the context jump: keep
            // the selected line if it survives the new filter and let
            // `after_action` force the fresh fetch.
            let anchor = state.selected_log_line().map(|l| LineAnchor::of(&l));
            state.logs.hide_health = !state.logs.hide_health;
            state.logs.pending_anchor = anchor;
            begin_rescope(state);
            true
        }
        // Source cycling, bound to Tab / Shift+Tab in this view.
        Action::CycleSourceFilter => {
            cycle_source_filter(state, 1);
            true
        }
        Action::CycleSourceFilterBack => {
            cycle_source_filter(state, -1);
            true
        }
        Action::SetWindowHour => set_window(state, TimeRange::Hour),
        Action::SetWindowDay => set_window(state, TimeRange::Day),
        Action::SetWindowWeek => set_window(state, TimeRange::Week),
        Action::ToggleWrap => {
            state.logs.wrap = !state.logs.wrap;
            // Reset horizontal offset when turning wrap ON — it would be a
            // no-op anyway and we don't want the offset to "stick" invisibly
            // and surprise the user the next time wrap goes off.
            if state.logs.wrap {
                state.logs.h_offset = 0;
            }
            true
        }
        // Horizontal scroll. Only meaningful when wrap is OFF — otherwise the
        // cell already spans rows and there's nothing to reveal. Eight chars
        // per keystroke is a reasonable middle ground: fine-grained enough to
        // line up an interesting span, coarse enough that you're not mashing
        // `l` to cross a long stack trace.
        Action::MoveLeft => {
            if !state.logs.wrap {
                state.logs.h_offset = state.logs.h_offset.saturating_sub(H_SCROLL_STEP);
            }
            true
        }
        Action::MoveRight => {
            if !state.logs.wrap {
                // Cap at `longest_msg - MIN_VISIBLE` so the last MIN_VISIBLE
                // characters of the longest message stay on screen. When
                // every message is short enough to fit comfortably, the cap
                // saturates to 0 and `l` becomes a no-op — no point letting
                // the user scroll content that's already fully visible.
                let max_msg = longest_message_chars(state);
                let cap = max_msg.saturating_sub(H_SCROLL_MIN_VISIBLE);
                let new_offset = state.logs.h_offset.saturating_add(H_SCROLL_STEP);
                state.logs.h_offset = new_offset.min(cap);
            }
            true
        }
        Action::StartSearch => {
            state.logs.search_input.reset();
            state.logs.search_active = true;
            true
        }
        Action::JumpToError => {
            start_error_hunt(state);
            true
        }
        Action::NextMatch => {
            jump_to_match(state, 1);
            true
        }
        Action::PrevMatch => {
            jump_to_match(state, -1);
            true
        }
        Action::OpenSelected => {
            // Enter opens the per-line detail view. Only meaningful when at
            // least one log line is rendered.
            if lines_len > 0 {
                state.view = crate::ui::state::View::LogDetail;
                state.logs.detail_pager.reset();
                state.logs.visual_anchor = None;
            }
            true
        }
        Action::MoveDown => {
            if lines_len > 0 {
                let at_bottom = state.logs.scroll + 1 >= lines_len;
                state.logs.scroll = (state.logs.scroll + 1).min(lines_len - 1);
                if at_bottom {
                    request_fetch_more(state);
                }
            }
            true
        }
        Action::MoveUp => {
            state.logs.scroll = state.logs.scroll.saturating_sub(1);
            true
        }
        Action::HalfPageDown => {
            if lines_len > 0 {
                let at_bottom = state.logs.scroll + HALF_PAGE >= lines_len;
                state.logs.scroll = (state.logs.scroll + HALF_PAGE).min(lines_len - 1);
                if at_bottom {
                    request_fetch_more(state);
                }
            }
            true
        }
        Action::HalfPageUp => {
            state.logs.scroll = state.logs.scroll.saturating_sub(HALF_PAGE);
            true
        }
        Action::GotoTop => {
            state.logs.scroll = 0;
            true
        }
        Action::GotoBottom => {
            if lines_len > 0 {
                state.logs.scroll = lines_len - 1;
            }
            // G is also a "give me everything" hint — always ask for more,
            // even when the cursor was already at the bottom. The drain in
            // app.rs coalesces a second press while a fetch is in flight.
            request_fetch_more(state);
            true
        }
        _ => false,
    }
}

/// Whether the logs view is showing the real-time stream: live mode is on and
/// the selected resource is a Container App (the only kind that has one).
pub fn live_tail_active(state: &AppState) -> bool {
    state.logs.live
        && state
            .selected_resource()
            .is_some_and(|r| r.kind == ResourceKind::ContainerApp)
}

/// Apply or clear the server-side text filter: a new fetch scope, so the
/// event loop is asked to refetch (it honours `refetch_requested` past the
/// loading debounce). The local search input is left alone — after a server
/// search it still highlights and `n`/`N` still step through the rows that
/// came back.
fn set_server_query(state: &mut AppState, query: Option<String>) {
    state.logs.server_query = query;
    state.logs.refetch_requested = true;
    state.logs.context_around = None;
    state.logs.pending_anchor = None;
    begin_rescope(state);
}

/// The fetch scope just changed (filter toggle, window, server search): the
/// caller's `after_action` launches the fetch for it. Orphan anything still
/// in flight, but keep the rows already on screen — marked stale — until the
/// new page lands, instead of blanking the table to "Loading logs…" for the
/// length of a round-trip. The cursor stays where it is meanwhile; the
/// landing page re-homes it (pending anchor, else the top).
fn begin_rescope(state: &mut AppState) {
    state.logs.generation = state.logs.generation.wrapping_add(1);
    let has_rows = state
        .selected_resource()
        .and_then(|r| state.logs.by_resource.get(&r.id))
        .is_some_and(|lines| !lines.is_empty());
    state.logs.stale = has_rows;
    if !has_rows {
        state.logs.scroll = 0;
        state.logs.view_top.set(0);
    }
    state.logs.visual_anchor = None;
    state.logs.error_hunt = false;
}

/// Invalidate `id`'s buffer for a change of feed (live ↔ historical): bump
/// the generation so in-flight results are dropped, and reset everything
/// that indexes into the old rows.
pub fn reset_buffer_scope(state: &mut AppState, id: &str) {
    state.logs.generation = state.logs.generation.wrapping_add(1);
    state.logs.stale = false;
    state.logs.by_resource.remove(id);
    state.logs.more_available.remove(id);
    state.logs.last_error = None;
    state.logs.context_around = None;
    state.logs.pending_anchor = None;
    state.logs.error_hunt = false;
    state.logs.scroll = 0;
    state.logs.view_top.set(0);
    state.logs.visual_anchor = None;
}

/// Rows kept while live-tailing; the oldest fall off the end.
pub const LIVE_BUFFER_CAP: usize = 5_000;

/// Merge freshly streamed lines into `resource_id`'s buffer (newest first,
/// like the historical pages). A cursor resting on the top row follows the
/// tail; anywhere else it stays on the line it was on, and the viewport and
/// any visual selection shift with it so new arrivals don't move the text
/// under the reader.
pub fn append_live_lines(state: &mut AppState, resource_id: &str, mut new: Vec<LogLine>) {
    if new.is_empty() {
        return;
    }
    let on_screen = state
        .selected_resource()
        .is_some_and(|r| r.id == resource_id);
    let old_scroll = state.logs.scroll;
    let pinned = on_screen && (old_scroll > 0 || state.logs.visual_anchor.is_some());
    let anchor = if pinned {
        state.selected_log_line().map(|l| LineAnchor::of(&l))
    } else {
        None
    };

    let buf = state
        .logs
        .by_resource
        .entry(resource_id.to_string())
        .or_default();
    buf.append(&mut new);
    // Streams from several replicas interleave, and each one opens with a
    // backlog, so arrival order is not time order.
    buf.sort_by_key(|l| std::cmp::Reverse(l.ts));
    buf.truncate(LIVE_BUFFER_CAP);

    if let Some(new_scroll) = anchor.and_then(|a| state.anchor_index(resource_id, &a)) {
        let shift = new_scroll.saturating_sub(old_scroll);
        state.logs.scroll = new_scroll;
        state.logs.view_top.set(state.logs.view_top.get() + shift);
        if let Some(v) = state.logs.visual_anchor.as_mut() {
            *v += shift;
        }
    }
}

/// Step the source filter through `[all] → A → B → … → last → [all]` over the
/// distinct `LogLine::source` values in the cached buffer, sorted so the cycle
/// order is stable while pages stream in. `direction` is `+1` (Tab) to advance
/// and `-1` (Shift+Tab) to go back; both wrap through the "all" (None) slot. A
/// current filter that no longer matches any cached source (e.g. after a window
/// change refetched the buffer) is treated as the "all" position. The line under
/// the cursor stays selected across the switch when it's still visible under the
/// new filter (otherwise the cursor lands on the nearest line by time), so
/// flipping sources keeps you oriented around the same moment in the stream.
fn cycle_source_filter(state: &mut AppState, direction: i32) {
    let Some(id) = state.selected_resource().map(|r| r.id.clone()) else {
        return;
    };
    let sources = distinct_sources(state, &id);
    if sources.is_empty() {
        return;
    }

    // Capture the line under the cursor before the filter changes; source
    // cycling is a synchronous client-side refilter, so we can re-select it
    // immediately against the new visible set (no refetch involved).
    let anchor = state.selected_log_line().map(|l| LineAnchor::of(&l));

    // Model the cycle as indices `0..=len` where `len` is the "all" slot, so
    // forward/back wrap cleanly through "all" with plain modular arithmetic. A
    // filter that no longer matches any cached source resets straight to "all".
    let all = sources.len() as i32;
    let next = match state.logs.source_filter.as_deref() {
        None => Some((all + direction).rem_euclid(all + 1)),
        Some(c) => sources
            .iter()
            .position(|s| s == c)
            .map(|i| (i as i32 + direction).rem_euclid(all + 1)),
    };
    state.logs.source_filter = match next {
        Some(n) if n != all => Some(sources[n as usize].clone()),
        _ => None,
    };
    // Re-select the same line under the new filter (or the nearest by time);
    // `anchor_index` reads `visible_log_lines`, which now reflects the filter we
    // just set. Center it so context is visible above and below.
    state.logs.scroll = anchor
        .and_then(|a| state.anchor_index(&id, &a))
        .unwrap_or(0);
    state.logs.view_top.set(0);
    state.logs.center_pending.set(true);
    state.logs.visual_anchor = None;
}

/// Distinct `LogLine::source` values in the cached buffer for `id`, sorted for a
/// stable cycle/tab order. Shared by the cycle handler and the tab-bar, which
/// calls this on every 250ms redraw — so the result is memoized in
/// `logs.sources_memo` keyed on the buffer fingerprint. Recomputing per frame
/// clones and sorts every cached line's source, and scroll-to-load grows the
/// buffer to thousands of rows.
fn distinct_sources(state: &AppState, id: &str) -> Vec<String> {
    let lines = state.logs.by_resource.get(id);
    let fingerprint: crate::ui::state::LogsBufferFingerprint = (
        id.to_string(),
        state.logs.generation,
        lines.map(|v| v.len()).unwrap_or(0),
        lines.and_then(|v| v.first()).map(|l| l.ts),
        lines.and_then(|v| v.last()).map(|l| l.ts),
    );
    if let Some((cached_for, cached)) = state.logs.sources_memo.borrow().as_ref() {
        if *cached_for == fingerprint {
            return cached.clone();
        }
    }
    let mut sources: Vec<String> = lines
        .map(|lines| lines.iter().map(|l| l.source.clone()).collect())
        .unwrap_or_default();
    sources.sort();
    sources.dedup();
    *state.logs.sources_memo.borrow_mut() = Some((fingerprint, sources.clone()));
    sources
}

/// True iff the log line's source or message contains `query` (case-insensitive
/// ASCII). Empty query never matches — callers should short-circuit so `n`
/// isn't a hidden GotoBottom alias.
pub(crate) fn line_matches(line: &LogLine, query: &str) -> bool {
    if query.is_empty() {
        return false;
    }
    let q = query.to_ascii_lowercase();
    line.source.to_ascii_lowercase().contains(&q) || line.message.to_ascii_lowercase().contains(&q)
}

/// Move the logs cursor to the next (`direction == 1`) or previous (`-1`)
/// matching line. No-op when the query is empty, no resource is selected, or
/// no line matches. The cursor stays put if there's exactly one match and it
/// is already selected — pressing `n` shouldn't reset position.
fn jump_to_match(state: &mut AppState, direction: i32) {
    let query = state.logs.search_input.value().to_string();
    if query.is_empty() {
        return;
    }
    let Some(resource_id) = state.selected_resource().map(|r| r.id.clone()) else {
        return;
    };
    let lines = state.visible_log_lines(&resource_id);
    if lines.is_empty() {
        return;
    }
    let cursor = state.logs.scroll.min(lines.len() - 1);
    let next = find_next_match(&lines, cursor, &query, direction);
    if let Some(idx) = next {
        state.logs.scroll = idx;
    }
}

/// Find the next/previous matching line index, starting *after* (or *before*)
/// `cursor` and wrapping around once.
fn find_next_match(
    lines: &[&LogLine],
    cursor: usize,
    query: &str,
    direction: i32,
) -> Option<usize> {
    if lines.is_empty() {
        return None;
    }
    let n = lines.len();
    let step: isize = if direction >= 0 { 1 } else { -1 };
    let mut idx = cursor as isize;
    for _ in 0..n {
        idx += step;
        if idx < 0 {
            idx = (n as isize) - 1;
        } else if idx >= n as isize {
            idx = 0;
        }
        if line_matches(lines[idx as usize], query) {
            return Some(idx as usize);
        }
    }
    // No other match — if the current line itself matches, stay put.
    if line_matches(lines[cursor], query) {
        Some(cursor)
    } else {
        None
    }
}

/// Move the cursor to the first error-level line strictly below it in the
/// visible buffer and center it. Returns whether one was found. Strictly-below
/// (not at-or-below) so repeated `E` presses step through successive errors,
/// mirroring `n` for search matches.
fn jump_to_next_error(state: &mut AppState, resource_id: &str) -> bool {
    let target = {
        let lines = state.visible_log_lines(resource_id);
        if lines.is_empty() {
            return false;
        }
        let cursor = state.logs.scroll.min(lines.len() - 1);
        lines[cursor + 1..]
            .iter()
            .position(|l| l.level == LogLevel::Error)
            .map(|off| cursor + 1 + off)
    };
    let Some(idx) = target else {
        return false;
    };
    state.logs.scroll = idx;
    state.logs.center_pending.set(true);
    true
}

/// `E`: seek the next error below the cursor. Resolves immediately when one is
/// already buffered; otherwise arms `error_hunt` and chains older-than fetches
/// — the event loop calls [`advance_error_hunt`] as each page lands. The header
/// shows a "searching…" chip while the hunt runs, and Esc cancels it.
fn start_error_hunt(state: &mut AppState) {
    let Some(id) = state.selected_resource().map(|r| r.id.clone()) else {
        return;
    };
    if jump_to_next_error(state, &id) {
        return;
    }
    if state.logs.more_available.get(&id).copied().unwrap_or(false) {
        state.logs.error_hunt = true;
        request_fetch_more(state);
    } else {
        state.set_status("no error below the cursor in this window");
    }
}

/// Continue an armed error hunt after a logs page landed: jump if the new rows
/// contain an error below the cursor, chain another fetch while older rows
/// remain, or end the hunt at the window boundary. Called from the event
/// loop's `LogsLoaded` handling.
pub(crate) fn advance_error_hunt(state: &mut AppState, resource_id: &str) {
    if !state.logs.error_hunt {
        return;
    }
    // A page for a different resource neither resolves nor cancels the hunt.
    if state.selected_resource().map(|r| r.id.clone()).as_deref() != Some(resource_id) {
        return;
    }
    if jump_to_next_error(state, resource_id) {
        state.logs.error_hunt = false;
        return;
    }
    if state
        .logs
        .more_available
        .get(resource_id)
        .copied()
        .unwrap_or(false)
    {
        request_fetch_more(state);
    } else {
        state.logs.error_hunt = false;
        state.set_status("no error found — reached the end of the window");
    }
}

/// Signal the event loop to fetch an older page for the currently-selected
/// resource. Guarded by `more_available` so we don't spam the workspace once
/// the user has reached the bottom of the window, and by `loading_more` so a
/// rapid `G`-press doesn't queue duplicate fetches.
fn request_fetch_more(state: &mut AppState) {
    if state.logs.loading || state.logs.loading_more {
        return;
    }
    let Some(id) = state.selected_resource().map(|r| r.id.clone()) else {
        return;
    };
    if !state.logs.more_available.get(&id).copied().unwrap_or(false) {
        return;
    }
    state.logs.fetch_more_requested = true;
}

fn set_window(state: &mut AppState, range: TimeRange) -> bool {
    if state.logs.range == range {
        return true;
    }
    state.logs.range = range;
    // A context window is pinned to one error's timestamp; choosing a different
    // range means the user wants the normal trailing window again.
    state.logs.context_around = None;
    state.logs.pending_anchor = None;
    begin_rescope(state);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::azure::logs::{LogLevel, LogLine};
    use crate::azure::resources::{Resource, ResourceKind};
    use crate::config::Config;
    use chrono::{Duration, Utc};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn r(kind: ResourceKind) -> Resource {
        Resource {
            id: "/r/one".into(),
            name: "alpha-func".into(),
            kind,
            location: "westeurope".into(),
            resource_group: "rg-demo".into(),
            subscription_id: "sub".into(),
            state: Some("Running".into()),
            created_at: None,
            modified_at: None,
            meta: Default::default(),
        }
    }

    fn line(off: i64, level: LogLevel, source: &str, msg: &str) -> LogLine {
        LogLine {
            ts: Utc::now() - Duration::minutes(off),
            level,
            source: source.into(),
            message: msg.into(),
            fields: Vec::new(),
        }
    }

    fn fixture(kind: ResourceKind) -> AppState {
        let mut s = AppState::new(Config::default());
        s.resources = vec![r(kind)];
        s.list_cursor = 0;
        s.view = View::Logs;
        s
    }

    #[test]
    fn live_lines_follow_the_tail_from_the_top_row() {
        let mut s = fixture(ResourceKind::ContainerApp);
        let id = s.resources[0].id.clone();
        s.logs.live = true;
        append_live_lines(&mut s, &id, vec![line(5, LogLevel::Info, "c", "old")]);
        // Arrival order is not time order: an older backlog line lands after.
        append_live_lines(
            &mut s,
            &id,
            vec![
                line(1, LogLevel::Info, "c", "new"),
                line(9, LogLevel::Info, "c", "older"),
            ],
        );
        let msgs: Vec<&str> = s.logs.by_resource[&id]
            .iter()
            .map(|l| l.message.as_str())
            .collect();
        assert_eq!(msgs, ["new", "old", "older"]);
        assert_eq!(s.logs.scroll, 0, "cursor on the top row follows the tail");
    }

    #[test]
    fn live_lines_keep_a_scrolled_cursor_on_its_line() {
        let mut s = fixture(ResourceKind::ContainerApp);
        let id = s.resources[0].id.clone();
        s.logs.live = true;
        append_live_lines(
            &mut s,
            &id,
            vec![
                line(5, LogLevel::Info, "c", "a"),
                line(6, LogLevel::Info, "c", "b"),
                line(7, LogLevel::Info, "c", "c"),
            ],
        );
        s.logs.scroll = 1;
        s.logs.view_top.set(1);
        append_live_lines(
            &mut s,
            &id,
            vec![
                line(1, LogLevel::Info, "c", "x"),
                line(2, LogLevel::Info, "c", "y"),
            ],
        );
        assert_eq!(s.selected_log_line().unwrap().message, "b");
        assert_eq!(s.logs.scroll, 3);
        assert_eq!(s.logs.view_top.get(), 3, "viewport moves with the cursor");
    }

    #[test]
    fn live_buffer_is_capped() {
        let mut s = fixture(ResourceKind::ContainerApp);
        let id = s.resources[0].id.clone();
        let many = (0..LIVE_BUFFER_CAP as i64 + 10)
            .map(|i| line(i, LogLevel::Info, "c", "m"))
            .collect();
        append_live_lines(&mut s, &id, many);
        assert_eq!(s.logs.by_resource[&id].len(), LIVE_BUFFER_CAP);
    }

    #[test]
    fn live_tail_toggle_is_container_app_only() {
        let mut s = fixture(ResourceKind::FunctionApp);
        assert!(handle(Action::ToggleLiveTail, &mut s));
        assert!(!s.logs.live);

        let mut s = fixture(ResourceKind::ContainerApp);
        let id = s.resources[0].id.clone();
        s.logs
            .by_resource
            .insert(id.clone(), vec![line(1, LogLevel::Info, "c", "history")]);
        let generation = s.logs.generation;
        assert!(handle(Action::ToggleLiveTail, &mut s));
        assert!(s.logs.live && live_tail_active(&s));
        assert!(!s.logs.by_resource.contains_key(&id), "buffer is replaced");
        assert_ne!(s.logs.generation, generation, "in-flight fetch goes stale");
    }

    #[test]
    fn server_side_filters_are_inert_in_live_tail() {
        let mut s = fixture(ResourceKind::ContainerApp);
        let id = s.resources[0].id.clone();
        s.logs.live = true;
        append_live_lines(&mut s, &id, vec![line(1, LogLevel::Info, "c", "m")]);
        for action in [
            Action::ToggleErrorsOnly,
            Action::ToggleHideHealth,
            Action::SetWindowDay,
        ] {
            assert!(handle(action, &mut s));
        }
        assert!(!s.logs.errors_only && !s.logs.hide_health);
        assert_eq!(s.logs.by_resource[&id].len(), 1, "stream buffer survives");
    }

    #[test]
    fn source_filter_cycles_through_sorted_sources_and_back_to_all() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        state.logs.by_resource.insert(
            id.clone(),
            vec![
                line(1, LogLevel::Info, "reports", "from the app"),
                line(2, LogLevel::Info, "http-auth", "from the middleware"),
                line(3, LogLevel::Info, "reports", "more app output"),
            ],
        );
        state.logs.scroll = 2;

        // all → http-auth → reports → all (alphabetical), cursor reset each step.
        assert!(handle(Action::CycleSourceFilter, &mut state));
        assert_eq!(state.logs.source_filter.as_deref(), Some("http-auth"));
        assert_eq!(state.logs.scroll, 0);
        assert_eq!(state.visible_log_lines(&id).len(), 1);

        assert!(handle(Action::CycleSourceFilter, &mut state));
        assert_eq!(state.logs.source_filter.as_deref(), Some("reports"));
        assert_eq!(state.visible_log_lines(&id).len(), 2);

        assert!(handle(Action::CycleSourceFilter, &mut state));
        assert_eq!(state.logs.source_filter, None);
        assert_eq!(state.visible_log_lines(&id).len(), 3);
    }

    #[test]
    fn source_cycle_keeps_the_selected_line() {
        // Selecting a line, then Tab-ing to the source it belongs to, should keep
        // the cursor on that exact line rather than resetting to the top.
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        state.logs.by_resource.insert(
            id.clone(),
            vec![
                line(1, LogLevel::Info, "reports", "alpha"),
                line(2, LogLevel::Info, "http-auth", "beta"),
                line(3, LogLevel::Info, "reports", "gamma"),
            ],
        );
        // Cursor on the http-auth line ("beta") in the unfiltered view.
        state.logs.scroll = 1;
        assert_eq!(state.selected_log_line().unwrap().message, "beta");

        // Tab to the http-auth filter: the same line is the only one visible and
        // stays selected.
        assert!(handle(Action::CycleSourceFilter, &mut state));
        assert_eq!(state.logs.source_filter.as_deref(), Some("http-auth"));
        assert_eq!(state.selected_log_line().unwrap().message, "beta");
    }

    #[test]
    fn jump_to_error_moves_to_next_error_below_cursor() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        state.logs.by_resource.insert(
            id,
            vec![
                line(1, LogLevel::Error, "app", "top error"),
                line(2, LogLevel::Info, "app", "hello"),
                line(3, LogLevel::Error, "app", "boom"),
            ],
        );
        state.logs.scroll = 0;

        // Strictly below the cursor: skips the error the cursor sits on.
        assert!(handle(Action::JumpToError, &mut state));
        assert_eq!(state.logs.scroll, 2);
        assert!(state.logs.center_pending.get());
        assert!(!state.logs.error_hunt, "resolved in-buffer, no hunt needed");
    }

    #[test]
    fn jump_to_error_arms_hunt_and_chains_fetch_when_not_buffered() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        state
            .logs
            .by_resource
            .insert(id.clone(), vec![line(1, LogLevel::Info, "app", "hello")]);
        state.logs.more_available.insert(id, true);

        assert!(handle(Action::JumpToError, &mut state));
        assert!(state.logs.error_hunt);
        assert!(state.logs.fetch_more_requested);
        assert_eq!(state.logs.scroll, 0, "cursor stays until an error lands");
    }

    #[test]
    fn jump_to_error_reports_when_window_complete() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        state
            .logs
            .by_resource
            .insert(id.clone(), vec![line(1, LogLevel::Info, "app", "hello")]);
        state.logs.more_available.insert(id, false);

        assert!(handle(Action::JumpToError, &mut state));
        assert!(!state.logs.error_hunt);
        assert!(!state.logs.fetch_more_requested);
        assert!(state.status_message.is_some());
    }

    #[test]
    fn esc_cancels_error_hunt_without_leaving_view() {
        let mut state = fixture(ResourceKind::ContainerApp);
        state.logs.error_hunt = true;
        // Consumed by the hunt cancel — must NOT fall through to the global
        // Back handler (which would pop the view).
        assert!(handle(Action::Back, &mut state));
        assert!(!state.logs.error_hunt);
    }

    #[test]
    fn esc_cancels_pending_anchor_chase_while_fetching() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let err = line(5, LogLevel::Error, "app", "boom");
        state.logs.pending_anchor = Some(LineAnchor::of(&err));
        state.logs.loading_more = true;
        assert!(handle(Action::Back, &mut state));
        assert!(state.logs.pending_anchor.is_none());
        // Without an in-flight fetch the anchor is inert; Esc falls through.
        state.logs.loading_more = false;
        state.logs.pending_anchor = Some(LineAnchor::of(&err));
        assert!(!handle(Action::Back, &mut state));
        assert!(state.logs.pending_anchor.is_some());
    }

    #[test]
    fn advance_error_hunt_jumps_when_appended_page_has_error() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        state.logs.error_hunt = true;
        state.logs.by_resource.insert(
            id.clone(),
            vec![
                line(1, LogLevel::Info, "app", "hello"),
                line(2, LogLevel::Error, "app", "boom"),
            ],
        );
        advance_error_hunt(&mut state, &id);
        assert!(!state.logs.error_hunt);
        assert_eq!(state.logs.scroll, 1);
        assert!(state.logs.center_pending.get());
    }

    #[test]
    fn advance_error_hunt_chains_or_ends_at_window_boundary() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        state.logs.error_hunt = true;
        state
            .logs
            .by_resource
            .insert(id.clone(), vec![line(1, LogLevel::Info, "app", "hello")]);

        // Older rows remain: keep hunting, chain another fetch.
        state.logs.more_available.insert(id.clone(), true);
        advance_error_hunt(&mut state, &id);
        assert!(state.logs.error_hunt);
        assert!(state.logs.fetch_more_requested);

        // Window exhausted: end the hunt and tell the user.
        state.logs.fetch_more_requested = false;
        state.logs.more_available.insert(id.clone(), false);
        advance_error_hunt(&mut state, &id);
        assert!(!state.logs.error_hunt);
        assert!(!state.logs.fetch_more_requested);
        assert!(state.status_message.is_some());
    }

    #[test]
    fn error_hunt_renders_searching_chip() {
        let theme = crate::ui::theme::Theme::catppuccin_mocha();
        let backend = TestBackend::new(160, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        state
            .logs
            .by_resource
            .insert(id, vec![line(1, LogLevel::Info, "app", "hello")]);
        state.logs.error_hunt = true;
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        assert!(s.contains("searching for next error"), "chip missing: {s}");
        assert!(s.contains("Esc cancels"));
    }

    #[test]
    fn errors_toggle_off_sets_context_anchor_and_bumps_generation() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        // Start in errors-only with one error line selected.
        state.logs.errors_only = true;
        let err = line(5, LogLevel::Error, "app", "boom");
        state.logs.by_resource.insert(id.clone(), vec![err.clone()]);
        state.logs.scroll = 0;
        let gen0 = state.logs.generation;

        assert!(handle(Action::ToggleErrorsOnly, &mut state));

        // Filter is off, the rows stay up (marked stale) while the refetch
        // runs, the generation advanced (so a stale in-flight page is
        // discarded), and a context window + anchor were armed around the
        // selected error.
        assert!(!state.logs.errors_only);
        assert!(state.logs.by_resource.contains_key(&id) && state.logs.stale);
        assert_eq!(state.logs.generation, gen0 + 1);
        assert_eq!(state.logs.context_around, Some(err.ts));
        assert_eq!(
            state
                .logs
                .pending_anchor
                .as_ref()
                .map(|a| a.message.as_str()),
            Some("boom")
        );
    }

    #[test]
    fn errors_toggle_on_arms_anchor_without_context_window() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        // All-logs view; select an error line, then turn errors-only ON.
        let err = line(2, LogLevel::Error, "app", "kaboom");
        state.logs.by_resource.insert(
            id.clone(),
            vec![line(1, LogLevel::Info, "app", "hello"), err.clone()],
        );
        state.logs.scroll = 1;

        assert!(handle(Action::ToggleErrorsOnly, &mut state));

        assert!(state.logs.errors_only);
        // Turning the filter ON is not a context jump — no centered window.
        assert_eq!(state.logs.context_around, None);
        // But the anchor is armed so the error stays selected after the refetch.
        assert_eq!(
            state
                .logs
                .pending_anchor
                .as_ref()
                .map(|a| a.message.as_str()),
            Some("kaboom")
        );
    }

    #[test]
    fn stale_source_filter_drops_back_to_all() {
        // A filter naming a source that's gone from the buffer (e.g. the
        // window changed and the refetch brought different rows) must clear
        // on the next cycle rather than walking a phantom list.
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        state
            .logs
            .by_resource
            .insert(id.clone(), vec![line(1, LogLevel::Info, "reports", "x")]);
        state.logs.source_filter = Some("gone".into());
        assert!(state.visible_log_lines(&id).is_empty());
        assert!(handle(Action::CycleSourceFilter, &mut state));
        assert_eq!(state.logs.source_filter, None);
    }

    #[test]
    fn render_shows_source_tabs_and_filtered_rows() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture(ResourceKind::ContainerApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(1, LogLevel::Info, "reports", "from the app"),
                line(2, LogLevel::Info, "http-auth", "from the middleware"),
            ],
        );
        state.logs.source_filter = Some("http-auth".into());
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        // Two sources → a tab-bar (with an "all" tab + each source + the cue),
        // and the active filter still narrows the rows shown.
        assert!(s.contains("source"), "tab-bar label in {s}");
        assert!(s.contains("all"));
        assert!(s.contains("http-auth"));
        assert!(s.contains("Tab to cycle"));
        assert!(s.contains("from the middleware"));
        assert!(!s.contains("from the app"), "filtered row leaked: {s}");
    }

    #[test]
    fn tab_cycles_source_forward_and_shift_tab_back() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = "/r/one".to_string();
        state.logs.by_resource.insert(
            id.clone(),
            vec![
                line(1, LogLevel::Info, "http-auth", "a"),
                line(2, LogLevel::Info, "reports", "b"),
            ],
        );
        // Forward: all → http-auth → reports → all (sorted order).
        assert!(handle(Action::CycleSourceFilter, &mut state));
        assert_eq!(state.logs.source_filter.as_deref(), Some("http-auth"));
        // Back from http-auth returns to all.
        assert!(handle(Action::CycleSourceFilterBack, &mut state));
        assert_eq!(state.logs.source_filter, None);
        // Back again wraps to the last source.
        assert!(handle(Action::CycleSourceFilterBack, &mut state));
        assert_eq!(state.logs.source_filter.as_deref(), Some("reports"));
    }

    #[test]
    fn renders_appgw_unsupported() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(80, 12);
        let mut term = Terminal::new(backend).unwrap();
        let state = fixture(ResourceKind::AppGateway);
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        assert!(s.contains("AppGW"));
    }

    #[test]
    fn renders_apim_request_rows() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture(ResourceKind::Apim);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(
                    1,
                    LogLevel::Info,
                    "ApiManagementGatewayLogs",
                    "200 GET /echo/resource  ·  22ms",
                ),
                line(
                    2,
                    LogLevel::Error,
                    "ApiManagementGatewayLogs",
                    "502 POST /orders  ·  31ms",
                ),
            ],
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        // Status codes surface in the level column; paths in the message.
        assert!(s.contains("200"));
        assert!(s.contains("502"));
        assert!(s.contains("/echo/resource"));
    }

    #[test]
    fn renders_loading() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(80, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.loading = true;
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        assert!(s.to_lowercase().contains("loading"));
    }

    #[test]
    fn renders_no_destination_error() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.last_error = Some("NoLogDestination".into());
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        assert!(s.to_lowercase().contains("diagnostic"));
    }

    #[test]
    fn friendly_log_error_extracts_message_and_code() {
        let raw = r#"azure api error 400: {"error":{"message":"The request had some invalid properties","code":"BadArgumentError","correlationId":"abc"}}"#;
        let out = friendly_log_error(raw);
        assert!(out.contains("The request had some invalid properties"));
        assert!(out.contains("BadArgumentError"));
        assert!(!out.contains("correlationId"));
    }

    #[test]
    fn friendly_log_error_walks_innererror_chain_for_real_diagnostic() {
        // Real Log Analytics shape: outer "BadArgumentError" is generic; the
        // useful detail lives in the deepest innererror.message.
        let raw = r#"azure api error 400: {"error":{"message":"The request had some invalid properties","code":"BadArgumentError","innererror":{"code":"SyntaxError","message":"A recognition error occurred","innererror":{"code":"SEM0100","message":"'where' operator: Failed to resolve column or table 'Success'"}}}}"#;
        let out = friendly_log_error(raw);
        assert!(
            out.contains("Failed to resolve column or table 'Success'"),
            "expected deepest message, got {out:?}",
        );
        assert!(
            out.contains("SEM0100"),
            "expected deepest code, got {out:?}"
        );
    }

    #[test]
    fn friendly_log_error_collapses_no_destination_variants() {
        for variant in [
            "NoLogDestination",
            "azure api error 404: {\"error\":{\"code\":\"PathNotFoundError\"}}",
            "diagnostic settings missing",
            // SEM0529: fuzzy union resolved zero tables — same root cause as
            // "no destination configured" from the user's perspective.
            r#"azure api error 400: {"error":{"message":"x","code":"BadArgumentError","innererror":{"code":"SemanticError","message":"union: must have at least one operand that can be evaluated successfully when running with 'Fuzzy' mode. (SEM0529)"}}}"#,
        ] {
            let out = friendly_log_error(variant);
            assert!(
                out.to_lowercase().contains("diagnostic"),
                "expected destination hint for {variant:?}, got {out:?}"
            );
        }
    }

    #[test]
    fn friendly_log_error_passes_through_plain_text() {
        let out = friendly_log_error("connection reset by peer");
        assert_eq!(out, "connection reset by peer");
    }

    #[test]
    fn renders_lines() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(1, LogLevel::Info, "AppTraces", "started"),
                line(2, LogLevel::Error, "AppExceptions", "boom"),
                line(3, LogLevel::Info, "AppRequests", "200 GET /healthz"),
            ],
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        assert!(s.contains("AppExceptions"));
        assert!(s.contains("started"));
        assert!(s.contains("200"));
    }

    #[test]
    fn toggle_errors_only_keeps_rows_up_as_stale() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state
            .logs
            .by_resource
            .insert("/r/one".into(), vec![line(1, LogLevel::Info, "x", "y")]);
        assert!(handle(Action::ToggleErrorsOnly, &mut state));
        assert!(state.logs.errors_only);
        // Not blanked: the previous rows are shown until the new page lands.
        assert_eq!(state.logs.by_resource["/r/one"].len(), 1);
        assert!(state.logs.stale);

        // `e` again (back to the original scope) while that fetch is still in
        // flight: still nothing blanks, and the header says what is shown.
        state.logs.loading = true;
        assert!(handle(Action::ToggleErrorsOnly, &mut state));
        assert!(!state.logs.errors_only);
        assert!(state.logs.stale);
        let theme = Theme::catppuccin_mocha();
        let mut term = Terminal::new(TestBackend::new(160, 12)).unwrap();
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        assert!(
            s.contains("updating… showing previous rows"),
            "chip missing: {s}"
        );
        assert!(!s.contains("Loading logs"), "table must not blank");
    }

    #[test]
    fn rescope_with_nothing_on_screen_is_a_plain_load() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.scroll = 7;
        assert!(handle(Action::ToggleErrorsOnly, &mut state));
        assert!(!state.logs.stale, "no rows to keep, nothing is stale");
        assert_eq!(state.logs.scroll, 0);
    }

    #[test]
    fn toggle_hide_health_keeps_rows_and_bumps_generation() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state
            .logs
            .by_resource
            .insert("/r/one".into(), vec![line(1, LogLevel::Info, "x", "y")]);
        let generation = state.logs.generation;
        assert!(handle(Action::ToggleHideHealth, &mut state));
        assert!(state.logs.hide_health);
        assert!(state.logs.by_resource.contains_key("/r/one") && state.logs.stale);
        assert_ne!(state.logs.generation, generation);
        // Second press turns it back off (still refetching).
        assert!(handle(Action::ToggleHideHealth, &mut state));
        assert!(!state.logs.hide_health);
    }

    #[test]
    fn back_is_not_consumed_by_view() {
        // Logs view must NOT consume Action::Back — it falls through to the
        // global handler which pops the view_stack. Consuming it here would
        // re-introduce bug_009: an explicit "back to Detail" arm overwrites
        // any older breadcrumb on the stack.
        let mut state = fixture(ResourceKind::FunctionApp);
        assert!(!handle(Action::Back, &mut state));
        assert_eq!(
            state.view,
            View::Logs,
            "view-local handler must not transition on Back"
        );
    }

    #[test]
    fn move_down_clamps() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(1, LogLevel::Info, "x", "a"),
                line(2, LogLevel::Info, "x", "b"),
            ],
        );
        assert!(handle(Action::MoveDown, &mut state));
        assert_eq!(state.logs.scroll, 1);
        assert!(handle(Action::MoveDown, &mut state));
        assert_eq!(state.logs.scroll, 1);
    }

    #[test]
    fn visual_line_toggle_anchors_and_clears() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(1, LogLevel::Info, "x", "a"),
                line(2, LogLevel::Info, "x", "b"),
                line(3, LogLevel::Info, "x", "c"),
            ],
        );
        state.logs.scroll = 1;
        // First V anchors at the current cursor; movement extends, anchor stays.
        assert!(handle(Action::ToggleVisualLine, &mut state));
        assert_eq!(state.logs.visual_anchor, Some(1));
        assert!(handle(Action::MoveDown, &mut state));
        assert_eq!(state.logs.scroll, 2);
        assert_eq!(state.logs.visual_anchor, Some(1));
        // Second V cancels.
        assert!(handle(Action::ToggleVisualLine, &mut state));
        assert_eq!(state.logs.visual_anchor, None);
    }

    #[test]
    fn esc_cancels_visual_selection_without_popping_view() {
        // While a selection is live, Back is consumed (cancels). With no
        // selection it must NOT be consumed — see `back_is_not_consumed_by_view`.
        let mut state = fixture(ResourceKind::FunctionApp);
        state
            .logs
            .by_resource
            .insert("/r/one".into(), vec![line(1, LogLevel::Info, "x", "a")]);
        assert!(handle(Action::ToggleVisualLine, &mut state));
        assert_eq!(state.logs.visual_anchor, Some(0));
        assert!(handle(Action::Back, &mut state));
        assert_eq!(state.logs.visual_anchor, None);
        // Now that it's cleared, Back falls through to the global handler again.
        assert!(!handle(Action::Back, &mut state));
    }

    #[test]
    fn changing_window_clears_visual_selection() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state
            .logs
            .by_resource
            .insert("/r/one".into(), vec![line(1, LogLevel::Info, "x", "a")]);
        assert!(handle(Action::ToggleVisualLine, &mut state));
        assert!(state.logs.visual_anchor.is_some());
        // A window change refetches the buffer, so the anchored index is stale.
        assert!(handle(Action::SetWindowWeek, &mut state));
        assert_eq!(state.logs.visual_anchor, None);
    }

    #[test]
    fn extract_status_works() {
        assert_eq!(extract_status("200 OK"), Some(200));
        assert_eq!(extract_status(" 404 Not Found"), Some(404));
        assert_eq!(extract_status("hello"), None);
    }

    #[test]
    fn toggle_wrap_flips_flag() {
        let mut state = fixture(ResourceKind::FunctionApp);
        assert!(!state.logs.wrap);
        assert!(handle(Action::ToggleWrap, &mut state));
        assert!(state.logs.wrap);
        assert!(handle(Action::ToggleWrap, &mut state));
        assert!(!state.logs.wrap);
    }

    #[test]
    fn toggle_wrap_on_resets_h_offset() {
        // Scrolling right then turning wrap on should reset the offset so
        // the row layout is sensible and stays sensible when wrap is later
        // toggled back off.
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.h_offset = 24;
        assert!(handle(Action::ToggleWrap, &mut state));
        assert!(state.logs.wrap);
        assert_eq!(state.logs.h_offset, 0);
    }

    /// Seed the logs cache with a single line whose message has the given
    /// character length, so horizontal-scroll tests have something to clamp
    /// against.
    fn seed_with_message(state: &mut AppState, message_chars: usize) {
        let id = state.selected_resource().unwrap().id.clone();
        let message = "x".repeat(message_chars);
        state.logs.by_resource.insert(
            id,
            vec![crate::azure::logs::LogLine {
                ts: chrono::Utc::now(),
                level: crate::azure::logs::LogLevel::Info,
                source: "AppLogs".into(),
                message,
                fields: vec![],
            }],
        );
    }

    #[test]
    fn move_left_right_scroll_horizontally_when_unwrapped() {
        let mut state = fixture(ResourceKind::FunctionApp);
        // Plenty of message room: 1000 chars - 20 min-visible = cap of 980.
        seed_with_message(&mut state, 1000);
        assert!(!state.logs.wrap);
        assert!(handle(Action::MoveRight, &mut state));
        assert_eq!(state.logs.h_offset, H_SCROLL_STEP);
        assert!(handle(Action::MoveRight, &mut state));
        assert_eq!(state.logs.h_offset, 2 * H_SCROLL_STEP);
        assert!(handle(Action::MoveLeft, &mut state));
        assert_eq!(state.logs.h_offset, H_SCROLL_STEP);
        // Saturating: extra MoveLeft beyond zero stays at zero.
        for _ in 0..5 {
            assert!(handle(Action::MoveLeft, &mut state));
        }
        assert_eq!(state.logs.h_offset, 0);
    }

    #[test]
    fn move_right_saturates_at_longest_message_minus_min_visible() {
        let mut state = fixture(ResourceKind::FunctionApp);
        // Message is 100 chars long — cap should be 100 - 20 = 80.
        seed_with_message(&mut state, 100);
        // Hammer MoveRight until it stops advancing.
        let mut last = state.logs.h_offset;
        for _ in 0..200 {
            assert!(handle(Action::MoveRight, &mut state));
            if state.logs.h_offset == last {
                break;
            }
            last = state.logs.h_offset;
        }
        assert_eq!(state.logs.h_offset, 80);
    }

    #[test]
    fn move_right_is_noop_when_longest_message_fits_in_min_visible() {
        // If every message is at most MIN_VISIBLE chars, the cap saturates
        // to 0 and `l` should never advance — there's nothing hidden to
        // scroll toward.
        let mut state = fixture(ResourceKind::FunctionApp);
        seed_with_message(&mut state, 15);
        for _ in 0..5 {
            assert!(handle(Action::MoveRight, &mut state));
        }
        assert_eq!(state.logs.h_offset, 0);
    }

    #[test]
    fn move_left_right_are_noop_when_wrap_is_on() {
        let mut state = fixture(ResourceKind::FunctionApp);
        seed_with_message(&mut state, 1000);
        state.logs.wrap = true;
        assert!(handle(Action::MoveRight, &mut state));
        assert!(handle(Action::MoveRight, &mut state));
        assert_eq!(state.logs.h_offset, 0);
    }

    #[test]
    fn apply_h_offset_prepends_ellipsis_and_slices_chars() {
        assert_eq!(apply_h_offset("hello world", 0), "hello world");
        assert_eq!(apply_h_offset("hello world", 6), "\u{2026}world");
        // UTF-8 safe: stepping past a multi-byte char.
        assert_eq!(apply_h_offset("naïve", 2), "\u{2026}ïve");
        // Past end of string: still emits the marker so the user can tell
        // the row is fully scrolled off.
        assert_eq!(apply_h_offset("abc", 10), "\u{2026}");
    }

    #[test]
    fn wrap_chars_chunks_long_strings() {
        let out = wrap_chars("abcdefghij", 4);
        assert_eq!(out, vec!["abcd", "efgh", "ij"]);
        let out = wrap_chars("short", 10);
        assert_eq!(out, vec!["short"]);
        let out = wrap_chars("", 4);
        assert_eq!(out, vec![""]);
    }

    #[test]
    fn line_height_is_one_without_wrap() {
        let l = line(0, LogLevel::Info, "src", &"x".repeat(200));
        assert_eq!(line_height(&l, false, 32, 40), 1);
        // With wrap on, a 200-char message in a 40-wide column takes 5 rows.
        assert_eq!(line_height(&l, true, 32, 40), 5);
    }

    #[test]
    fn visible_range_keeps_tall_cursor_row_visible_in_wrap_mode() {
        // Three lines: a, big, c. With wrap and a small viewport, the cursor
        // row (the 4-cell middle one) must stay visible even though it fills the
        // whole area on its own.
        //
        let lines = [
            line(1, LogLevel::Info, "s", "a"),
            line(2, LogLevel::Info, "s", &"x".repeat(80)),
            line(3, LogLevel::Info, "s", "c"),
        ];
        // 20-wide message column → middle row is 4 cells tall; data_height 4
        // forces it to be the only row.
        let lines: Vec<&LogLine> = lines.iter().collect();
        let (start, end) = visible_range(&lines, 1, 1, 4, true, 32, 20);
        assert_eq!((start, end), (1, 1));
    }

    #[test]
    fn edge_scroll_keeps_window_until_cursor_crosses_an_edge() {
        // Ten 1-cell rows, a 3-row viewport (no wrap).
        let lines: Vec<LogLine> = (0..10)
            .map(|i| line(i, LogLevel::Info, "s", &format!("line {i}")))
            .collect();
        let lines: Vec<&LogLine> = lines.iter().collect();
        let vr = |top, cur| visible_range(&lines, top, cur, 3, false, 32, 40);

        // Cursor moving down *within* the window leaves it anchored…
        assert_eq!(vr(0, 0), (0, 2));
        assert_eq!(vr(0, 1), (0, 2));
        assert_eq!(vr(0, 2), (0, 2)); // sitting on the bottom edge — still no scroll
                                      // …one past the bottom edge → scroll down by one, cursor pinned to bottom.
        assert_eq!(vr(0, 3), (1, 3));
        // Cursor above the top edge → scroll up, cursor pinned to the top.
        assert_eq!(vr(5, 4), (4, 6));
        // Cursor already inside a window anchored at 5 → unchanged.
        assert_eq!(vr(5, 6), (5, 7));
    }

    #[test]
    fn visible_range_clamps_stale_top_so_short_buffer_pins_to_row_zero() {
        // Buffer smaller than the viewport: a stale high `view_top` must not
        // leave blank space — the window snaps back so row 0 is visible.
        let lines: Vec<LogLine> = (0..3).map(|i| line(i, LogLevel::Info, "s", "x")).collect();
        let lines: Vec<&LogLine> = lines.iter().collect();
        assert_eq!(visible_range(&lines, 2, 2, 10, false, 32, 40), (0, 2));
    }

    #[test]
    fn render_persists_and_advances_view_top_on_scroll_past_bottom() {
        let theme = Theme::catppuccin_mocha();
        // Short terminal so the buffer overflows the viewport.
        let backend = TestBackend::new(100, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture(ResourceKind::FunctionApp);
        let id = state.resources[0].id.clone();
        let lines: Vec<LogLine> = (0..50)
            .map(|i| line(i, LogLevel::Info, "src", &format!("message {i}")))
            .collect();
        state.logs.by_resource.insert(id, lines);

        // First frame: cursor at the top, window pinned to the top.
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        assert_eq!(state.logs.view_top.get(), 0);

        // Drive the cursor well past the bottom of the viewport, redraw: the
        // window must follow it down, keeping it visible.
        for _ in 0..30 {
            handle(Action::MoveDown, &mut state);
        }
        assert_eq!(state.logs.scroll, 30);
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let top = state.logs.view_top.get();
        assert!(top > 0, "window should have scrolled down, view_top={top}");
        assert!(top <= 30, "cursor must stay visible, view_top={top}");

        // Back to the top: the window follows back up to row 0.
        handle(Action::GotoTop, &mut state);
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        assert_eq!(state.logs.view_top.get(), 0);
    }

    #[test]
    fn find_matches_returns_all_case_insensitive_byte_ranges() {
        let v = "Error: an Error happened (error code 42)";
        let m = find_matches(v, "error");
        assert_eq!(m, vec![(0, 5), (10, 15), (26, 31)]);
        // Slicing must round-trip the original characters.
        for (s, e) in m {
            assert_eq!(v[s..e].to_lowercase(), "error");
        }
    }

    #[test]
    fn find_matches_handles_overlap_and_empty() {
        // No overlap on a 2-letter query repeated in "aaa".
        assert_eq!(find_matches("aaa", "aa"), vec![(0, 2)]);
        // Empty query never matches.
        assert!(find_matches("anything", "").is_empty());
        // Empty value never matches.
        assert!(find_matches("", "x").is_empty());
    }

    #[test]
    fn build_spans_splits_on_match_boundaries() {
        let base = Style::default().fg(Color::Reset);
        let hi = Style::default().bg(Color::Yellow);
        let v = "foo bar foo";
        let matches = find_matches(v, "foo");
        let spans = build_spans(v, &matches, base, hi);
        // foo|" bar "|foo  → 3 spans
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].content, "foo");
        assert_eq!(spans[1].content, " bar ");
        assert_eq!(spans[2].content, "foo");
        assert_eq!(spans[0].style, hi);
        assert_eq!(spans[1].style, base);
        assert_eq!(spans[2].style, hi);
    }

    #[test]
    fn start_search_sets_flag() {
        let mut state = fixture(ResourceKind::FunctionApp);
        assert!(handle(Action::StartSearch, &mut state));
        assert!(state.logs.search_active);
    }

    #[test]
    fn back_while_search_active_clears_and_consumes() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.search_active = true;
        state.logs.search_input = tui_input::Input::default().with_value("error".to_string());
        assert!(handle(Action::Back, &mut state));
        assert!(!state.logs.search_active);
        assert!(
            state.logs.search_input.value().is_empty(),
            "Esc removes the filter — matches the storage views' behaviour"
        );
        // Back is consumed (does not fall through to the global semantic-parent
        // navigation).
    }

    #[test]
    fn enter_while_search_active_commits_and_jumps() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(1, LogLevel::Info, "x", "hello"),
                line(2, LogLevel::Info, "x", "ERROR rate limited"),
                line(3, LogLevel::Info, "x", "world"),
            ],
        );
        state.logs.search_active = true;
        state.logs.search_input = state
            .logs
            .search_input
            .clone()
            .with_value("error".to_string());
        state.logs.scroll = 0;
        assert!(handle(Action::OpenSelected, &mut state));
        assert!(!state.logs.search_active);
        assert_eq!(state.logs.scroll, 1, "cursor jumps to first match");
    }

    #[test]
    fn next_match_wraps_and_prev_match_steps_back() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(1, LogLevel::Info, "x", "first match here"),
                line(2, LogLevel::Info, "x", "no hit"),
                line(3, LogLevel::Info, "x", "second match here"),
            ],
        );
        state.logs.search_input = state
            .logs
            .search_input
            .clone()
            .with_value("match".to_string());
        state.logs.scroll = 0;

        // n → next match is index 2.
        assert!(handle(Action::NextMatch, &mut state));
        assert_eq!(state.logs.scroll, 2);
        // n again → wraps back to index 0.
        assert!(handle(Action::NextMatch, &mut state));
        assert_eq!(state.logs.scroll, 0);
        // N → steps backwards (wrap), so it lands on index 2 again.
        assert!(handle(Action::PrevMatch, &mut state));
        assert_eq!(state.logs.scroll, 2);
    }

    #[test]
    fn next_match_with_empty_query_is_noop() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(1, LogLevel::Info, "x", "a"),
                line(2, LogLevel::Info, "x", "b"),
            ],
        );
        state.logs.scroll = 0;
        // Action still consumed (true) so the global handler doesn't try to
        // re-handle, but cursor must not move with no query.
        assert!(handle(Action::NextMatch, &mut state));
        assert_eq!(state.logs.scroll, 0);
    }

    #[test]
    fn next_match_no_hits_keeps_cursor() {
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(1, LogLevel::Info, "x", "a"),
                line(2, LogLevel::Info, "x", "b"),
            ],
        );
        state.logs.scroll = 1;
        state.logs.search_input = state
            .logs
            .search_input
            .clone()
            .with_value("zzz".to_string());
        assert!(handle(Action::NextMatch, &mut state));
        assert_eq!(state.logs.scroll, 1);
    }

    #[test]
    fn renders_search_box_when_active() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![line(1, LogLevel::Info, "AppTraces", "hello world")],
        );
        state.logs.search_active = true;
        state.logs.search_input = state
            .logs
            .search_input
            .clone()
            .with_value("hello".to_string());
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        assert!(s.contains("/hello"), "expected the search query bar");
        assert!(s.contains("hello"), "expected the matching log line");
    }

    #[test]
    fn goto_bottom_requests_fetch_more_when_more_available() {
        let mut state = fixture(ResourceKind::ContainerApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(1, LogLevel::Info, "x", "a"),
                line(2, LogLevel::Info, "x", "b"),
            ],
        );
        state.logs.more_available.insert("/r/one".into(), true);
        assert!(handle(Action::GotoBottom, &mut state));
        assert!(
            state.logs.fetch_more_requested,
            "G with more_available should ask the event loop for an older page"
        );
    }

    #[test]
    fn goto_bottom_does_not_request_when_window_exhausted() {
        let mut state = fixture(ResourceKind::ContainerApp);
        state
            .logs
            .by_resource
            .insert("/r/one".into(), vec![line(1, LogLevel::Info, "x", "a")]);
        state.logs.more_available.insert("/r/one".into(), false);
        assert!(handle(Action::GotoBottom, &mut state));
        assert!(
            !state.logs.fetch_more_requested,
            "G after window-complete must not pester the workspace again"
        );
    }

    #[test]
    fn move_down_at_last_row_requests_fetch_more() {
        let mut state = fixture(ResourceKind::ContainerApp);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![
                line(1, LogLevel::Info, "x", "a"),
                line(2, LogLevel::Info, "x", "b"),
            ],
        );
        state.logs.more_available.insert("/r/one".into(), true);
        state.logs.scroll = 1; // already on the last row
        assert!(handle(Action::MoveDown, &mut state));
        assert!(state.logs.fetch_more_requested);
    }

    #[test]
    fn fetch_more_request_suppressed_while_loading_more() {
        let mut state = fixture(ResourceKind::ContainerApp);
        state
            .logs
            .by_resource
            .insert("/r/one".into(), vec![line(1, LogLevel::Info, "x", "a")]);
        state.logs.more_available.insert("/r/one".into(), true);
        state.logs.loading_more = true;
        assert!(handle(Action::GotoBottom, &mut state));
        assert!(
            !state.logs.fetch_more_requested,
            "in-flight fetch must coalesce repeated G presses"
        );
    }

    #[test]
    fn renders_wrapped_message() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 16);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.wrap = true;
        let long = "Executed Functions.http_app_func (Failed, Id=385960) ".repeat(2);
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![line(
                1,
                LogLevel::Error,
                "FunctionAppLogs/FunctionAppLogs",
                &long,
            )],
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        // The end of the second copy should be visible after wrapping, which
        // it would not be when the row is truncated to a single line.
        assert!(
            s.contains("Id=385960"),
            "expected wrapped content, got:\n{s}"
        );
    }

    #[test]
    fn renders_wrapped_message_tail_on_narrow_terminal() {
        // Regression: below ~82 columns the Table layout shrinks the columns
        // past their constraints, but the wrap widths were computed from the
        // fixed-width assumption — declared row heights came out too small
        // and the wrapped tail was clipped. The wrap math now runs the same
        // layout the Table runs, so the tail must survive at any width.
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(60, 24);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture(ResourceKind::FunctionApp);
        state.logs.wrap = true;
        state.logs.by_resource.insert(
            "/r/one".into(),
            vec![line(
                1,
                LogLevel::Error,
                "FunctionAppLogs/FunctionAppLogs",
                "Executed Functions.http_app_func failed TAIL_MARKER_END",
            )],
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        assert!(
            s.contains("MARKER_END"),
            "wrapped tail must be visible on a 60-col terminal, got:\n{s}"
        );
    }

    #[test]
    fn distinct_sources_memoizes_and_invalidates_on_buffer_change() {
        let mut state = fixture(ResourceKind::ContainerApp);
        let id = state.resources[0].id.clone();
        state.logs.by_resource.insert(
            id.clone(),
            vec![
                line(1, LogLevel::Info, "reports", "a"),
                line(2, LogLevel::Info, "http-auth", "b"),
            ],
        );
        assert_eq!(distinct_sources(&state, &id), ["http-auth", "reports"]);
        assert!(
            state.logs.sources_memo.borrow().is_some(),
            "first computation must populate the memo"
        );

        // Unchanged buffer → served from the memo (same result).
        assert_eq!(distinct_sources(&state, &id), ["http-auth", "reports"]);

        // A page append (new row count / tail timestamp) must invalidate.
        state
            .logs
            .by_resource
            .get_mut(&id)
            .unwrap()
            .push(line(3, LogLevel::Info, "worker", "c"));
        assert_eq!(
            distinct_sources(&state, &id),
            ["http-auth", "reports", "worker"],
            "memo must be recomputed once the buffer grows"
        );
    }

    #[test]
    fn ctrl_s_promotes_the_query_to_a_server_filter_and_esc_undoes_it() {
        let mut state = fixture(ResourceKind::FunctionApp);
        let id = state.resources[0].id.clone();
        state
            .logs
            .by_resource
            .insert(id.clone(), vec![line(1, LogLevel::Info, "app", "hello")]);
        let generation = state.logs.generation;

        // Enter stays local: no refetch, buffer untouched.
        handle(Action::StartSearch, &mut state);
        state.logs.search_input = tui_input::Input::default().with_value("timeout".into());
        assert!(handle(Action::OpenSelected, &mut state));
        assert!(state.logs.server_query.is_none());
        assert!(!state.logs.refetch_requested);
        assert!(state.logs.by_resource.contains_key(&id));

        // Ctrl-s on the committed query: new fetch scope.
        assert!(handle(Action::ServerSearch, &mut state));
        assert_eq!(state.logs.server_query.as_deref(), Some("timeout"));
        assert!(state.logs.refetch_requested);
        assert!(
            state.logs.by_resource.contains_key(&id) && state.logs.stale,
            "old rows stay up until the filtered page lands"
        );
        assert_ne!(state.logs.generation, generation, "stale fetches orphaned");
        assert_eq!(
            state.logs.search_input.value(),
            "timeout",
            "still highlights"
        );

        // Pressing it again for the same text does not relaunch the query.
        state.logs.refetch_requested = false;
        assert!(handle(Action::ServerSearch, &mut state));
        assert!(!state.logs.refetch_requested);

        // Esc clears the filter (and refetches) before leaving the view.
        assert!(handle(Action::Back, &mut state));
        assert!(state.logs.server_query.is_none());
        assert!(state.logs.refetch_requested);
        assert!(!handle(Action::Back, &mut state), "next Esc leaves");
    }

    #[test]
    fn ctrl_s_commits_straight_from_the_search_box_and_needs_a_query() {
        let mut state = fixture(ResourceKind::FunctionApp);
        handle(Action::StartSearch, &mut state);
        // Empty box: nothing is launched.
        assert!(handle(Action::ServerSearch, &mut state));
        assert!(state.logs.server_query.is_none());
        assert!(!state.logs.refetch_requested);

        handle(Action::StartSearch, &mut state);
        state.logs.search_input = tui_input::Input::default().with_value("  boom ".into());
        assert!(handle(Action::ServerSearch, &mut state));
        assert!(!state.logs.search_active, "box closes");
        assert_eq!(state.logs.server_query.as_deref(), Some("boom"));

        // Shown loudly while active.
        let theme = Theme::catppuccin_mocha();
        let mut term = Terminal::new(TestBackend::new(160, 12)).unwrap();
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let s = format!("{:?}", term.backend().buffer());
        assert!(s.contains("server filter: \"boom\""), "chip missing");
    }

    #[test]
    fn reopening_logs_drops_a_server_filter_with_its_filtered_rows() {
        let mut state = fixture(ResourceKind::FunctionApp);
        let id = state.resources[0].id.clone();
        state.logs.server_query = Some("x".into());
        state
            .logs
            .by_resource
            .insert(id.clone(), vec![line(1, LogLevel::Info, "app", "x")]);
        state.logs.reset_view_filters();
        assert!(state.logs.server_query.is_none());
        assert!(!state.logs.by_resource.contains_key(&id));
    }
}
