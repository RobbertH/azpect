//! Shared row-level behaviour for every cursor-driven table or list.
//!
//! The counterpart of [`crate::ui::pager`] for row views. A view draws its
//! table through [`render_table`]; one that paints rows by hand asks
//! [`RowSelect::selects`] which rows to highlight and calls
//! [`RowSelect::track`] (or [`split_bar`] + [`finish_list`] to also get the
//! fallback search). That is the whole opt-in: the event loop then provides
//!
//! - `V` — visual-line selection from the cursor row, `y` yanks every row in
//!   it (each row's normal `y` payload, one per line), `Esc` cancels;
//! - `/` — for views with no filter of their own, a search over the rows as
//!   displayed: matches highlighted, `Enter` jumps to the first, `n` / `N`
//!   cycle. Views that already narrow their list with `/` keep doing so —
//!   their handler consumes the key before this fallback sees it.
//!
//! Lists of named things add a `/` filter and favorites on top of this — see
//! [`crate::ui::list_nav`].
//!
//! Nothing here knows a view's data model. The cursor is moved by replaying
//! `j` / `k` through the view's own handler, and row text for searching is
//! read back from the rendered table, so "what you search is what you see".

use std::cell::{Cell, RefCell};

use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, StatefulWidget, Table, TableState};
use ratatui::Frame;
use tui_input::Input;

use crate::ui::pager::find_matches;
use crate::ui::state::{AppState, View};
use crate::ui::theme::Theme;

/// Rows rendered per off-screen pass when collecting searchable text.
const TEXT_CHUNK: usize = 64;
/// Above this many rows the fallback search is skipped rather than re-read
/// the whole table every frame.
const TEXT_ROW_CAP: usize = 20_000;
/// The gutter mark every table uses for its cursor row.
const CURSOR_MARK: &str = "▍";
/// Marks a favorite.
const STAR: &str = "★";
/// What a list whose rows can be starred draws left of its first column, when
/// there is nothing to mark: room for the cursor mark, the star, and a space
/// after each. Column headers of hand-painted lists start with this.
pub const LIST_GUTTER: &str = "    ";
/// Columns [`LIST_GUTTER`] takes up.
pub const LIST_GUTTER_W: u16 = LIST_GUTTER.len() as u16;

#[derive(Debug, Default)]
pub struct RowSelect {
    /// Visual-line anchor; the selection spans anchor..=cursor.
    pub visual_anchor: Option<usize>,
    /// The fallback `/` box has focus.
    pub search_active: bool,
    pub search_input: Input,
    /// View the selection / search belong to; see [`Self::sync_view`].
    owner: Option<View>,
    /// Cursor row and row count of the last frame, published by the render
    /// pass.
    cursor: Cell<usize>,
    len: Cell<usize>,
    /// View that last rendered through this module — row keys only apply
    /// while it is still the one on screen.
    view: Cell<Option<View>>,
    /// Row text of the last frame, collected only while a search is in use.
    texts: RefCell<Vec<String>>,
}

impl RowSelect {
    /// A hand-painted list announces its cursor row each frame.
    pub fn track(&self, view: View, cursor: usize, len: usize) {
        self.view.set(Some(view));
        self.cursor.set(cursor);
        self.len.set(len);
    }

    /// Called by the event loop before each key: a selection or search never
    /// follows the user into a different view.
    pub fn sync_view(&mut self, view: View) {
        if self.owner != Some(view) {
            self.clear();
            self.owner = Some(view);
        }
    }

    /// The visual-line span as inclusive row bounds, clamped to the rows
    /// that exist — `None` outside visual mode.
    pub fn selection(&self) -> Option<(usize, usize)> {
        let last = self.len.get().checked_sub(1)?;
        let anchor = self.visual_anchor?.min(last);
        let cursor = self.cursor.get().min(last);
        Some((anchor.min(cursor), anchor.max(cursor)))
    }

    /// Whether `view` (the one on screen) drew its rows through this module.
    pub fn tracks(&self, view: View) -> bool {
        self.view.get() == Some(view)
    }

    pub fn cursor(&self) -> usize {
        self.cursor.get()
    }

    /// Row count of the last frame.
    pub fn len(&self) -> usize {
        self.len.get()
    }

    pub fn is_empty(&self) -> bool {
        self.len.get() == 0
    }

    pub fn query(&self) -> &str {
        self.search_input.value()
    }

    pub fn search_in_use(&self) -> bool {
        self.search_active || !self.query().is_empty()
    }

    /// Should row `i` carry the selection highlight, given the cursor row?
    pub fn selects(&self, i: usize, cursor: usize) -> bool {
        match self.visual_anchor {
            Some(anchor) => i >= anchor.min(cursor) && i <= anchor.max(cursor),
            None => i == cursor,
        }
    }

    /// Drop the selection and any search — the rows underneath changed.
    pub fn clear(&mut self) {
        self.visual_anchor = None;
        self.search_active = false;
        self.search_input.reset();
    }

    /// Next row matching the query, searching from `from` in `direction`
    /// and wrapping. `inclusive` lets `from` itself count.
    pub fn find(&self, from: usize, direction: i32, inclusive: bool) -> Option<usize> {
        let texts = self.texts.borrow();
        let n = texts.len();
        if n == 0 || self.query().is_empty() {
            return None;
        }
        let from = from.min(n - 1);
        let first = if inclusive { 0 } else { 1 };
        (first..=n)
            .map(|step| {
                if direction > 0 {
                    (from + step) % n
                } else {
                    (from + n - (step % n)) % n
                }
            })
            .find(|&i| !find_matches(&texts[i], self.query()).is_empty())
    }

    fn match_summary(&self, cursor: usize) -> String {
        let texts = self.texts.borrow();
        let hits: Vec<usize> = texts
            .iter()
            .enumerate()
            .filter(|(_, t)| !find_matches(t, self.query()).is_empty())
            .map(|(i, _)| i)
            .collect();
        if hits.is_empty() {
            return "  no matches · Esc clear".to_string();
        }
        let at = hits
            .iter()
            .position(|&i| i == cursor)
            .map(|p| (p + 1).to_string())
            .unwrap_or_else(|| "–".to_string());
        format!("  row {at}/{} · n/N next/prev · Esc clear", hits.len())
    }
}

/// Panes narrower than this keep their full width for content.
const GUTTER_MIN_PANE: u16 = 24;

/// Carve the line-number gutter off the left of `area`: wide enough for the
/// largest number (`len`) plus a space. Returns `(gutter, rest)`; the gutter
/// is zero-width when there is nothing to number or no room to spare.
///
/// Numbers are 1-based positions in the list *as shown* (after any filter),
/// which is exactly what `:N` jumps to.
pub fn split_gutter(area: Rect, len: usize, show: bool) -> (Rect, Rect) {
    if !show || len == 0 || area.width < GUTTER_MIN_PANE {
        return (Rect::new(area.x, area.y, 0, area.height), area);
    }
    let width = len.to_string().len() as u16 + 1;
    let parts = Layout::horizontal([Constraint::Length(width), Constraint::Min(0)]).split(area);
    (parts[0], parts[1])
}

/// Write row `index`'s 1-based number into the gutter at screen row `y`.
pub fn paint_number(
    frame: &mut Frame,
    gutter: Rect,
    y: u16,
    index: usize,
    is_cursor: bool,
    theme: &Theme,
) {
    if gutter.width < 2 || y < gutter.top() || y >= gutter.bottom() {
        return;
    }
    let style = if is_cursor {
        Style::default().fg(theme.fg).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.muted)
    };
    let text = format!("{:>w$}", index + 1, w = gutter.width as usize - 1);
    frame.buffer_mut().set_string(gutter.x, y, text, style);
}

/// Number the rows of a hand-painted list: `body` is where its rows were
/// drawn one per line, starting at row index `first`.
pub fn number_rows(
    frame: &mut Frame,
    gutter: Rect,
    body: Rect,
    first: usize,
    (cursor, len): (usize, usize),
    theme: &Theme,
) {
    for (offset, y) in (body.top()..body.bottom()).enumerate() {
        let index = first + offset;
        if index >= len {
            break;
        }
        paint_number(frame, gutter, y, index, index == cursor, theme);
    }
}

/// Where a table stands: the (already clamped) cursor row, how many rows it
/// has, the view's persisted scroll offset, and which rows are favorites.
pub struct Rows<'a> {
    pub cursor: usize,
    pub len: usize,
    pub view_top: &'a Cell<usize>,
    /// Is row `i` starred? `None` for tables whose rows can't be — they don't
    /// spend a column on it.
    pub starred: Option<Box<dyn Fn(usize) -> bool + 'a>>,
}

/// [`LIST_GUTTER`] filled in for one row of a hand-painted list.
pub fn row_gutter(selected: bool, starred: bool, theme: &Theme) -> [Span<'static>; 4] {
    [
        Span::raw(if selected { CURSOR_MARK } else { " " }),
        Span::raw(" "),
        Span::styled(
            if starred { STAR } else { " " },
            Style::default().fg(theme.favorite),
        ),
        Span::raw(" "),
    ]
}

/// Draw a list view's table in the house style — `header` over `body`, the
/// cursor row highlighted — through [`render_table`].
#[allow(clippy::too_many_arguments)]
pub fn render_list<'a, R, W>(
    frame: &mut Frame,
    area: Rect,
    header: ratatui::widgets::Row<'a>,
    body: R,
    widths: W,
    at: Rows<'_>,
    state: &AppState,
    theme: &Theme,
) where
    R: IntoIterator,
    R::Item: Into<ratatui::widgets::Row<'a>>,
    W: IntoIterator,
    W::Item: Into<Constraint>,
{
    let table = Table::new(body, widths)
        .header(header)
        .row_highlight_style(theme.selection())
        .highlight_symbol(if at.starred.is_some() {
            "▍   "
        } else {
            "▍ "
        })
        .column_spacing(2);
    render_table(frame, area, table, at, state, theme);
}

/// Draw a cursor-driven `table` — the one way a view puts a table on screen.
///
/// On top of the plain
/// stateful render this publishes the cursor for the shared row keys, paints
/// a visual-line selection, and serves the fallback search (bar, match
/// highlight, searchable row text).
pub fn render_table(
    frame: &mut Frame,
    area: Rect,
    table: Table<'_>,
    at: Rows<'_>,
    state: &AppState,
    theme: &Theme,
) {
    let Rows {
        cursor,
        len,
        view_top,
        starred,
    } = at;
    let rows = &state.rows;
    rows.track(state.view, cursor, len);

    let searching = rows.search_in_use() && area.height > 2;
    let (bar, body) = if searching {
        let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(area);
        (Some(parts[0]), parts[1])
    } else {
        (None, area)
    };
    let (gutter, body) = split_gutter(body, len, state.config.line_numbers);
    // Kept only when its text has to be read back for the search.
    let for_text = searching.then(|| table.clone());

    let mut ts = TableState::default().with_offset(view_top.get());
    ts.select(Some(cursor));
    frame.render_stateful_widget(table, body, &mut ts);
    view_top.set(ts.offset());

    // Rows are one line tall, so the cursor's gutter mark fixes where every
    // other row landed — no need to know the header height up front.
    let buf = frame.buffer_mut();
    let cursor_y = (body.top()..body.bottom()).find(|&y| buf[(body.x, y)].symbol() == CURSOR_MARK);
    let Some(cursor_y) = cursor_y else {
        return;
    };
    let on_screen = cursor.saturating_sub(ts.offset());
    let first_row_y = cursor_y.saturating_sub(on_screen as u16);
    let screen_y = |i: usize| -> Option<u16> {
        let y = first_row_y as usize + i.checked_sub(ts.offset())?;
        (y < body.bottom() as usize).then_some(y as u16)
    };

    for i in ts.offset()..len {
        let Some(y) = screen_y(i) else {
            break;
        };
        paint_number(frame, gutter, y, i, i == cursor, theme);
    }
    let buf = frame.buffer_mut();

    if let Some(anchor) = rows.visual_anchor {
        let anchor = anchor.min(len.saturating_sub(1));
        let sel = theme.selection();
        for i in anchor.min(cursor)..=anchor.max(cursor) {
            if let Some(y) = screen_y(i) {
                buf.set_style(Rect::new(body.x, y, body.width, 1), sel);
            }
        }
    }

    // After the selection, so a star keeps its color on selected rows.
    if let Some(starred) = starred.filter(|_| body.width > LIST_GUTTER_W) {
        for i in ts.offset()..len {
            let Some(y) = screen_y(i) else {
                break;
            };
            if starred(i) {
                buf[(body.x + 2, y)].set_symbol(STAR).set_fg(theme.favorite);
            }
        }
    }

    if let (Some(bar), Some(table)) = (bar, for_text) {
        let header_rows = first_row_y.saturating_sub(body.y);
        *rows.texts.borrow_mut() = if len <= TEXT_ROW_CAP {
            table_texts(table, len, header_rows, body.width)
        } else {
            Vec::new()
        };
        let matched = Rect::new(body.x, first_row_y, body.width, body.bottom() - first_row_y);
        paint_search(frame, bar, matched, cursor, len, state, theme);
    }
}

/// Reserve the fallback search bar's line for a hand-painted list: returns
/// the bar (when a search is live) and the area left for the rows. Pair with
/// [`finish_list`] once the rows are drawn.
pub fn split_bar(state: &AppState, area: Rect) -> (Option<Rect>, Rect) {
    if state.rows.search_in_use() && area.height > 2 {
        let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(area);
        (Some(parts[0]), parts[1])
    } else {
        (None, area)
    }
}

/// The hand-painted counterpart of [`render_table`]: after a view has drawn
/// its own rows into `body`, publish the cursor and serve the fallback
/// search. `texts` yields the text of every row (not just the visible ones)
/// and is only called while a search is live.
pub fn finish_list(
    frame: &mut Frame,
    (bar, body): (Option<Rect>, Rect),
    view: View,
    (cursor, len): (usize, usize),
    texts: impl FnOnce() -> Vec<String>,
    state: &AppState,
    theme: &Theme,
) {
    let Some(bar) = bar else {
        // No search live: the row count is all the shared keys need, and
        // `texts` stays uncalled.
        state.rows.track(view, cursor, len);
        return;
    };
    let texts = texts();
    state.rows.track(view, cursor, len);
    *state.rows.texts.borrow_mut() = texts;
    paint_search(frame, bar, body, cursor, len, state, theme);
}

/// Highlight query matches in the rows drawn in `matched` and draw the bar.
fn paint_search(
    frame: &mut Frame,
    bar: Rect,
    matched: Rect,
    cursor: usize,
    len: usize,
    state: &AppState,
    theme: &Theme,
) {
    let rows = &state.rows;
    let query = rows.query();
    let hi = Style::default()
        .bg(theme.favorite)
        .fg(Color::Black)
        .add_modifier(Modifier::BOLD);
    let buf = frame.buffer_mut();
    for y in matched.top()..matched.bottom() {
        highlight_matches(buf, Rect::new(matched.x, y, matched.width, 1), query, hi);
    }

    let mut spans = vec![
        Span::styled("/", Style::default().fg(theme.accent)),
        Span::styled(query.to_string(), Style::default().fg(theme.fg)),
    ];
    if rows.search_active {
        spans.push(Span::styled("█", Style::default().fg(theme.accent)));
    } else if len > TEXT_ROW_CAP {
        spans.push(Span::styled(
            "  too many rows to search · Esc clear",
            Style::default().fg(theme.muted),
        ));
    } else {
        spans.push(Span::styled(
            rows.match_summary(cursor),
            Style::default().fg(theme.muted),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), bar);
}

/// The text of every row of `table` as it is displayed, read back by
/// rendering it off screen a chunk at a time (the widget keeps its rows
/// private, and a single buffer tall enough for a long list would be huge).
fn table_texts(table: Table<'_>, len: usize, header_rows: u16, width: u16) -> Vec<String> {
    let mut out = Vec::with_capacity(len);
    let area = Rect::new(0, 0, width, header_rows + TEXT_CHUNK as u16);
    let mut buf = Buffer::empty(area);
    let mut offset = 0;
    while offset < len {
        buf.reset();
        let mut ts = TableState::default().with_offset(offset);
        StatefulWidget::render(table.clone(), area, &mut buf, &mut ts);
        for row in 0..TEXT_CHUNK.min(len - offset) {
            out.push(row_text(&buf, header_rows + row as u16, area).0);
        }
        offset += TEXT_CHUNK;
    }
    out
}

/// One buffer row as a string, plus the x of the cell each byte came from.
fn row_text(buf: &Buffer, y: u16, area: Rect) -> (String, Vec<u16>) {
    let mut text = String::new();
    let mut xs = Vec::new();
    for x in area.left()..area.right() {
        let symbol = buf[(x, y)].symbol();
        xs.extend(std::iter::repeat_n(x, symbol.len()));
        text.push_str(symbol);
    }
    let trimmed = text.trim_end().len();
    text.truncate(trimmed);
    xs.truncate(trimmed);
    (text, xs)
}

/// Restyle the cells of one screen row that fall inside a query match.
fn highlight_matches(buf: &mut Buffer, row: Rect, query: &str, style: Style) {
    let (text, xs) = row_text(buf, row.y, row);
    for (start, end) in find_matches(&text, query) {
        for &x in &xs[start..end] {
            buf[(x, row.y)].set_style(style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use ratatui::backend::TestBackend;
    use ratatui::widgets::Row;
    use ratatui::Terminal;

    fn table(n: usize) -> Table<'static> {
        let rows: Vec<Row> = (0..n)
            .map(|i| Row::new(vec![format!("item-{i}"), format!("value {}", i * 7)]))
            .collect();
        Table::new(rows, [Constraint::Length(12), Constraint::Min(5)])
            .header(Row::new(vec!["NAME", "VALUE"]))
            .row_highlight_style(Theme::catppuccin_mocha().selection())
            .highlight_symbol("▍ ")
    }

    fn draw(state: &AppState, n: usize, cursor: usize, top: &Cell<usize>) -> Buffer {
        let theme = Theme::catppuccin_mocha();
        let mut term = Terminal::new(TestBackend::new(40, 8)).unwrap();
        term.draw(|f| {
            let at = Rows {
                cursor,
                len: n,
                view_top: top,
                starred: None,
            };
            render_table(f, f.area(), table(n), at, state, &theme)
        })
        .unwrap();
        term.backend().buffer().clone()
    }

    fn selected_rows(buf: &Buffer) -> Vec<String> {
        let theme = Theme::catppuccin_mocha();
        (0..buf.area.height)
            .filter(|&y| buf[(5, y)].bg == theme.selection_bg)
            .map(|y| row_text(buf, y, buf.area).0)
            .collect()
    }

    #[test]
    fn publishes_cursor_and_keeps_the_offset() {
        let state = AppState::new(Config::default());
        let top = Cell::new(0);
        let buf = draw(&state, 30, 20, &top);
        assert!(state.rows.tracks(state.view));
        assert_eq!(state.rows.cursor(), 20);
        assert!(top.get() > 0, "offset must follow the cursor");
        assert_eq!(selected_rows(&buf).len(), 1);
        assert!(selected_rows(&buf)[0].contains("item-20"));
    }

    #[test]
    fn visual_range_is_painted_and_clipped_to_the_viewport() {
        let mut state = AppState::new(Config::default());
        let top = Cell::new(0);
        state.rows.visual_anchor = Some(1);
        let rows = selected_rows(&draw(&state, 30, 3, &top));
        assert_eq!(rows.len(), 3);
        assert!(rows[0].contains("item-1") && rows[2].contains("item-3"));

        // Anchor far above the window: only the visible part is painted, and
        // never the header.
        state.rows.visual_anchor = Some(0);
        let buf = draw(&state, 30, 25, &top);
        let rows = selected_rows(&buf);
        assert_eq!(rows.len(), 7, "all 7 body rows of an 8-row pane");
        assert!(rows.iter().all(|r| r.contains("item-")), "{rows:?}");
        assert!(state.rows.selects(10, 25) && !state.rows.selects(26, 25));
    }

    #[test]
    fn search_reads_row_text_highlights_and_finds() {
        let mut state = AppState::new(Config::default());
        let top = Cell::new(0);
        state.rows.search_input = Input::default().with_value("ITEM-2".into());
        let buf = draw(&state, 30, 0, &top);

        // Bar on the first line, with a position readout once committed.
        let bar = row_text(&buf, 0, buf.area).0;
        assert!(bar.starts_with("/ITEM-2") && bar.contains("/11"), "{bar}");
        // Every row was read back, not just the visible ones.
        assert_eq!(state.rows.texts.borrow().len(), 30);
        assert!(state.rows.texts.borrow()[29].starts_with("item-29"));
        // Case-insensitive, wrapping search in both directions.
        assert_eq!(state.rows.find(0, 1, true), Some(2));
        assert_eq!(state.rows.find(2, 1, false), Some(20));
        assert_eq!(state.rows.find(2, -1, false), Some(29));
        // The visible match is highlighted.
        let theme = Theme::catppuccin_mocha();
        let hit = (0..8u16).any(|y| (0..40u16).any(|x| buf[(x, y)].bg == theme.favorite));
        assert!(hit, "no highlighted match cell");

        state.rows.clear();
        assert!(state.rows.find(0, 1, true).is_none());
    }

    #[test]
    fn gutter_numbers_follow_the_scroll_offset() {
        let mut state = AppState::new(Config::default());
        let top = Cell::new(0);
        // Off by default: rows start at the pane's left edge.
        let plain = draw(&state, 120, 100, &top);
        assert!(row_text(&plain, 7, plain.area).0.starts_with("▍ item-100"));
        state.config.line_numbers = true;
        let top = Cell::new(0);
        let buf = draw(&state, 120, 100, &top);
        // Header row is unnumbered; body rows carry their 1-based position.
        assert!(row_text(&buf, 0, buf.area)
            .0
            .trim_start()
            .starts_with("NAME"));
        let numbered: Vec<String> = (1..8).map(|y| row_text(&buf, y, buf.area).0).collect();
        assert!(
            numbered.last().unwrap().starts_with("101 ▍ item-100"),
            "{numbered:?}"
        );
        assert!(numbered[0].starts_with(" 95 "), "{numbered:?}");
        assert_eq!(state.rows.len(), 120);

        // Too narrow or empty: no gutter is carved.
        let (g, rest) = split_gutter(Rect::new(0, 0, 10, 5), 50, true);
        assert_eq!((g.width, rest.width), (0, 10));
        let (g, _) = split_gutter(Rect::new(0, 0, 80, 5), 0, true);
        assert_eq!(g.width, 0);
        let (g, rest) = split_gutter(Rect::new(0, 0, 80, 5), 1234, true);
        assert_eq!((g.width, rest.x), (5, 5));
        let (g, rest) = split_gutter(Rect::new(0, 0, 80, 5), 1234, false);
        assert_eq!((g.width, rest.width), (0, 80));
    }
}
