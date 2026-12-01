//! The one text pager every scrollable text view shares.
//!
//! Views used to each carry a bare `u16` scroll offset and a hand-copied
//! `j`/`k` handler, so anything beyond scrolling (`/` search, `V` select,
//! `n`/`N`) existed only where someone remembered to re-implement it. A view
//! now owns a [`Pager`], hands it the lines to show from `render`, and
//! registers it in [`AppState::active_pager`] — the event loop then drives the
//! whole vim-flavoured keyset for it, with no per-view key handling:
//!
//! - `j`/`k`, `Ctrl-d`/`Ctrl-u`, `g g`/`G` move a line cursor (long wrapped
//!   lines scroll row by row, so nothing is unreachable);
//! - `/` opens a search box, `Enter` jumps to the first match, `n`/`N` cycle,
//!   matches are highlighted live;
//! - `V` starts a visual-line selection, `y` yanks it;
//! - `Esc` peels one layer at a time: search box → selection → committed
//!   query → (unconsumed) back.
//!
//! The pager wraps lines itself (hard wrap on display width) instead of
//! leaning on `Paragraph`'s wrapping, so the row arithmetic used for
//! scrolling, the cursor bar and the match highlights is exact by
//! construction. `render` publishes the measured layout through a `RefCell`;
//! the key handler reads it back — the same render-publishes / handler-clamps
//! idiom as `AppState::scroll_max`.
//!
//! [`AppState::active_pager`]: crate::ui::state::AppState::active_pager

use std::cell::{Cell, RefCell};

use crossterm::event::{Event as CtEvent, KeyEvent};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;
use tui_input::backend::crossterm::EventHandler;
use tui_input::Input;
use unicode_width::UnicodeWidthChar;

use crate::ui::events::Action;
use crate::ui::theme::Theme;

/// Footer fragment naming the keys every pager view answers to. Views append
/// their own extras (`o portal`, `r refresh`, …) rather than retyping these.
pub const FOOTER_KEYS: &str = "j/k move  / search  n/N match  V select  y yank";

const HALF_PAGE: usize = 10;
const TAB: &str = "    ";

/// What the last `render` measured; lets the key handler work in wrapped rows
/// without re-deriving the document.
#[derive(Debug, Default, Clone)]
struct PageLayout {
    /// Plain text of every logical line (search and yank read these).
    texts: Vec<String>,
    /// Wrapped row count of every logical line.
    heights: Vec<usize>,
    /// Rows available to the body.
    viewport: usize,
    /// Columns available to the body.
    width: usize,
}

/// Result of offering an action to the pager.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The pager acted on the action; the view / global handlers must not.
    pub consumed: bool,
    /// A status-line message to surface (e.g. "no match").
    pub status: Option<String>,
}

impl Outcome {
    fn consumed() -> Self {
        Outcome {
            consumed: true,
            status: None,
        }
    }
    fn ignored() -> Self {
        Outcome::default()
    }
    fn with_status(msg: String) -> Self {
        Outcome {
            consumed: true,
            status: Some(msg),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Pager {
    /// Logical line under the cursor.
    cursor: usize,
    /// Visual-line anchor; the selection spans anchor..=cursor.
    visual_anchor: Option<usize>,
    /// The `/` box has focus: printable keys go to `search_input`.
    search_active: bool,
    search_input: Input,
    /// First visible wrapped row. `render` clamps and persists it.
    top: Cell<usize>,
    layout: RefCell<PageLayout>,
}

impl Pager {
    /// Back to the top with no search or selection — call when the view is
    /// pointed at a different document.
    pub fn reset(&mut self) {
        *self = Pager::default();
    }

    pub fn search_active(&self) -> bool {
        self.search_active
    }

    #[cfg(test)]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Number of lines in the document as last rendered.
    pub fn line_count(&self) -> usize {
        self.layout.borrow().texts.len()
    }

    /// Put the cursor on line `index` (0-based) — `:N`. The next render
    /// scrolls it into view.
    pub fn goto(&mut self, index: usize) {
        self.cursor = index.min(self.line_count().saturating_sub(1));
    }

    /// The search box, for the event loop's shared text-input routing.
    pub fn search_input_mut(&mut self) -> &mut Input {
        &mut self.search_input
    }

    /// Feed a raw keystroke into the focused search box.
    pub fn type_key(&mut self, key: KeyEvent) {
        self.search_input.handle_event(&CtEvent::Key(key));
    }

    /// The visually selected lines, newline-joined — `None` outside visual
    /// mode, so the caller falls back to the view's whole-document yank.
    pub fn selection_text(&self) -> Option<String> {
        let anchor = self.visual_anchor?;
        let layout = self.layout.borrow();
        let last = layout.texts.len().checked_sub(1)?;
        let (a, c) = (anchor.min(last), self.cursor.min(last));
        Some(layout.texts[a.min(c)..=a.max(c)].join("\n"))
    }

    /// End visual mode (a yank consumes the selection, vim-style).
    pub fn clear_selection(&mut self) {
        self.visual_anchor = None;
    }

    /// Draw `lines` into `area` and publish the layout for the key handler.
    /// The caller owns the surrounding chrome (border, title, footer) and its
    /// own empty / loading / error states.
    pub fn render(
        &self,
        frame: &mut Frame,
        area: Rect,
        lines: &[Line<'_>],
        numbers: bool,
        theme: &Theme,
    ) {
        let query = self.search_input.value().to_string();
        let show_bar = (self.search_active || !query.is_empty()) && area.height > 1;
        let (bar, body) = if show_bar {
            let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(area);
            (Some(parts[0]), parts[1])
        } else {
            (None, area)
        };

        let (gutter, body) = crate::ui::rows::split_gutter(body, lines.len(), numbers);
        let width = body.width.max(1) as usize;
        let viewport = body.height as usize;
        let texts: Vec<String> = lines.iter().map(plain_text).collect();
        let heights: Vec<usize> = texts.iter().map(|t| row_starts(t, width).len()).collect();
        let total: usize = heights.iter().sum();

        let cursor = self.cursor.min(texts.len().saturating_sub(1));
        let selected = match self.visual_anchor {
            Some(a) => {
                let a = a.min(texts.len().saturating_sub(1));
                a.min(cursor)..=a.max(cursor)
            }
            None => cursor..=cursor,
        };

        // Keep the stored offset inside the document, then pull a cursor line
        // that is wholly off-screen (search jump, resize) back into view. A
        // line that is only partly visible is left alone: `j`/`k` scroll
        // through tall lines row by row.
        let mut top = self.top.get().min(total.saturating_sub(viewport));
        if !texts.is_empty() && viewport > 0 {
            let start: usize = heights[..cursor].iter().sum();
            let h = heights[cursor];
            if start + h <= top {
                top = start;
            } else if start >= top + viewport {
                top = if h >= viewport {
                    start
                } else {
                    start + h - viewport
                };
            }
        }
        self.top.set(top);

        let hi = Style::default()
            .bg(theme.favorite)
            .fg(Color::Black)
            .add_modifier(Modifier::BOLD);
        let sel = theme.selection();

        let mut out: Vec<Line<'static>> = Vec::with_capacity(viewport);
        // (screen row, line index) of each line's first wrapped row on screen.
        let mut numbered: Vec<(u16, usize)> = Vec::new();
        let mut row = 0usize; // global wrapped-row index of the current line's first row
        for (idx, line) in lines.iter().enumerate() {
            let h = heights[idx];
            if row + h <= top {
                row += h;
                continue;
            }
            if row >= top + viewport {
                break;
            }
            let cells = styled_cells(line);
            let matched = match_flags(&texts[idx], &query, cells.len());
            let starts = row_starts(&texts[idx], width);
            let is_selected = selected.contains(&idx);
            for (r, &from) in starts.iter().enumerate() {
                let global = row + r;
                if global < top {
                    continue;
                }
                if global >= top + viewport {
                    break;
                }
                if r == 0 {
                    numbered.push((body.y + out.len() as u16, idx));
                }
                let to = starts.get(r + 1).copied().unwrap_or(cells.len());
                out.push(build_row(
                    &cells[from..to],
                    &matched[from..to],
                    is_selected.then_some(sel),
                    hi,
                    width,
                ));
            }
            row += h;
        }
        frame.render_widget(Paragraph::new(out), body);
        for (y, idx) in numbered {
            crate::ui::rows::paint_number(frame, gutter, y, idx, idx == cursor, theme);
        }

        if let Some(bar) = bar {
            self.render_bar(frame, bar, &texts, cursor, theme);
        }

        *self.layout.borrow_mut() = PageLayout {
            texts,
            heights,
            viewport,
            width,
        };
    }

    fn render_bar(
        &self,
        frame: &mut Frame,
        area: Rect,
        texts: &[String],
        cursor: usize,
        theme: &Theme,
    ) {
        let query = self.search_input.value();
        let mut spans = vec![
            Span::styled("/", Style::default().fg(theme.accent)),
            Span::styled(query.to_string(), Style::default().fg(theme.fg)),
        ];
        if self.search_active {
            spans.push(Span::styled("█", Style::default().fg(theme.accent)));
        } else {
            let hits: Vec<usize> = texts
                .iter()
                .enumerate()
                .filter(|(_, t)| !find_matches(t, query).is_empty())
                .map(|(i, _)| i)
                .collect();
            let note = if hits.is_empty() {
                "  no matches · Esc clear".to_string()
            } else {
                let at = hits
                    .iter()
                    .position(|&i| i == cursor)
                    .map(|p| (p + 1).to_string())
                    .unwrap_or_else(|| "–".to_string());
                format!("  line {at}/{} · n/N next/prev · Esc clear", hits.len())
            };
            spans.push(Span::styled(note, Style::default().fg(theme.muted)));
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), area);
    }

    /// Offer `action` to the pager. Unconsumed actions (`Back` with nothing
    /// left to dismiss, view-specific keys) fall through to the view.
    pub fn handle(&mut self, action: Action) -> Outcome {
        if self.search_active {
            match action {
                Action::Back => {
                    self.search_active = false;
                    self.search_input.reset();
                    return Outcome::consumed();
                }
                Action::OpenSelected => {
                    self.search_active = false;
                    return self.jump(1, true);
                }
                // Arrows / paging keep steering the document while typing.
                Action::MoveDown
                | Action::MoveUp
                | Action::HalfPageDown
                | Action::HalfPageUp
                | Action::GotoTop
                | Action::GotoBottom => {}
                _ => return Outcome::ignored(),
            }
        }

        match action {
            Action::Back => {
                if self.visual_anchor.take().is_some() {
                    return Outcome::consumed();
                }
                if !self.search_input.value().is_empty() {
                    self.search_input.reset();
                    return Outcome::consumed();
                }
                Outcome::ignored()
            }
            Action::StartSearch => {
                self.search_input.reset();
                self.search_active = true;
                Outcome::consumed()
            }
            Action::NextMatch => self.jump(1, false),
            Action::PrevMatch => self.jump(-1, false),
            Action::ToggleVisualLine => {
                self.visual_anchor = match self.visual_anchor {
                    Some(_) => None,
                    None => Some(self.clamped_cursor()),
                };
                Outcome::consumed()
            }
            Action::MoveDown => {
                self.step_down();
                Outcome::consumed()
            }
            Action::MoveUp => {
                self.step_up();
                Outcome::consumed()
            }
            Action::HalfPageDown => {
                for _ in 0..HALF_PAGE {
                    self.step_down();
                }
                Outcome::consumed()
            }
            Action::HalfPageUp => {
                for _ in 0..HALF_PAGE {
                    self.step_up();
                }
                Outcome::consumed()
            }
            Action::GotoTop => {
                self.cursor = 0;
                self.top.set(0);
                Outcome::consumed()
            }
            Action::GotoBottom => {
                let layout = self.layout.borrow();
                self.cursor = layout.texts.len().saturating_sub(1);
                let total: usize = layout.heights.iter().sum();
                self.top.set(total.saturating_sub(layout.viewport));
                Outcome::consumed()
            }
            _ => Outcome::ignored(),
        }
    }

    fn clamped_cursor(&self) -> usize {
        self.cursor
            .min(self.layout.borrow().texts.len().saturating_sub(1))
    }

    /// `j`: while the cursor line still runs below the viewport, reveal one
    /// more of its rows; once it is fully shown, move to the next line.
    fn step_down(&mut self) {
        let layout = self.layout.borrow();
        let n = layout.texts.len();
        if n == 0 {
            return;
        }
        let cursor = self.cursor.min(n - 1);
        let start: usize = layout.heights[..cursor].iter().sum();
        let top = self.top.get();
        if start + layout.heights[cursor] > top + layout.viewport {
            self.top.set(top + 1);
        } else if cursor + 1 < n {
            self.cursor = cursor + 1;
            return;
        }
        self.cursor = cursor;
    }

    /// `k`: mirror of [`Self::step_down`]. Entering a line taller than the
    /// viewport from below lands on its *last* rows, so walking up reads it
    /// in order too.
    fn step_up(&mut self) {
        let layout = self.layout.borrow();
        let n = layout.texts.len();
        if n == 0 {
            return;
        }
        let cursor = self.cursor.min(n - 1);
        let start: usize = layout.heights[..cursor].iter().sum();
        let top = self.top.get();
        if start < top {
            self.top.set(top - 1);
            self.cursor = cursor;
            return;
        }
        if cursor == 0 {
            self.cursor = 0;
            return;
        }
        let prev = cursor - 1;
        let prev_h = layout.heights[prev];
        let prev_start = start - prev_h;
        if prev_start < top {
            self.top.set(if prev_h > layout.viewport {
                prev_start + prev_h - layout.viewport
            } else {
                prev_start
            });
        }
        self.cursor = prev;
    }

    /// Move the cursor to the next (`direction > 0`) or previous matching
    /// line, wrapping around. `inclusive` lets the cursor line itself count —
    /// used when a fresh query is committed with Enter.
    fn jump(&mut self, direction: i32, inclusive: bool) -> Outcome {
        let query = self.search_input.value().to_string();
        if query.is_empty() {
            return Outcome::consumed();
        }
        let layout = self.layout.borrow();
        let n = layout.texts.len();
        if n == 0 {
            return Outcome::with_status(format!("no match for /{query}"));
        }
        let cursor = self.cursor.min(n - 1);
        let first = if inclusive { 0 } else { 1 };
        let hit = (first..=n).map(|step| {
            if direction > 0 {
                (cursor + step) % n
            } else {
                (cursor + n - (step % n)) % n
            }
        });
        let found = hit.into_iter().find_map(|i| {
            find_matches(&layout.texts[i], &query)
                .first()
                .map(|m| (i, m.0))
        });
        let Some((line, byte)) = found else {
            return Outcome::with_status(format!("no match for /{query}"));
        };

        // Bring the row holding the match on screen — inside a line taller
        // than the viewport the match can sit well below the line's first row.
        let text = &layout.texts[line];
        let char_idx = text[..byte].chars().count();
        let starts = row_starts(text, layout.width.max(1));
        let row_in_line = starts.iter().rposition(|&s| s <= char_idx).unwrap_or(0);
        let row: usize = layout.heights[..line].iter().sum::<usize>() + row_in_line;
        let top = self.top.get();
        if layout.viewport > 0 && (row < top || row >= top + layout.viewport) {
            self.top.set(row.saturating_sub(layout.viewport / 3));
        }
        self.cursor = line;
        Outcome::consumed()
    }
}

/// Locate every case-insensitive ASCII occurrence of `query` in `value`.
/// Returns byte ranges suitable for slicing `value` directly (the lowercase
/// transform preserves byte indices because non-ASCII bytes are untouched).
pub fn find_matches(value: &str, query: &str) -> Vec<(usize, usize)> {
    if query.is_empty() || value.is_empty() {
        return Vec::new();
    }
    let lower = value.to_ascii_lowercase();
    let q = query.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut from = 0;
    while from <= lower.len() {
        match lower[from..].find(&q) {
            Some(rel) => {
                let start = from + rel;
                let end = start + q.len();
                out.push((start, end));
                // Step at least one byte forward so back-to-back matches like
                // "aaa" with query "aa" terminate.
                from = end.max(start + 1);
            }
            None => break,
        }
    }
    out
}

/// A line's characters as the pager draws them: tabs expanded, other control
/// characters dropped (they have no cell width and would desync the wrap
/// arithmetic). [`plain_text`] and [`styled_cells`] both go through this, so
/// their indices line up.
fn display_chars(s: &str) -> impl Iterator<Item = char> + '_ {
    s.chars().flat_map(|c| {
        let (tab, single) = match c {
            '\t' => (Some(TAB.chars()), None),
            c if c.is_control() => (None, None),
            c => (None, Some(c)),
        };
        tab.into_iter().flatten().chain(single)
    })
}

fn plain_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .flat_map(|s| display_chars(s.content.as_ref()))
        .collect()
}

fn styled_cells(line: &Line<'_>) -> Vec<(char, Style)> {
    line.spans
        .iter()
        .flat_map(|s| {
            let style = line.style.patch(s.style);
            display_chars(s.content.as_ref()).map(move |c| (c, style))
        })
        .collect()
}

/// Per-character "inside a search match" flags for `text`.
fn match_flags(text: &str, query: &str, len: usize) -> Vec<bool> {
    let mut flags = vec![false; len];
    let matches = find_matches(text, query);
    if matches.is_empty() {
        return flags;
    }
    for (i, (byte, _)) in text.char_indices().enumerate() {
        if matches.iter().any(|&(s, e)| byte >= s && byte < e) {
            flags[i] = true;
        }
    }
    flags
}

/// Char index at which each wrapped row of `text` begins — always at least
/// one row, so an empty line still occupies a row. Hard wrap on display
/// width: logs, JSON and XML are full of long unbroken tokens that word wrap
/// would leave ragged.
fn row_starts(text: &str, width: usize) -> Vec<usize> {
    let mut starts = vec![0];
    let mut used = 0usize;
    for (i, c) in text.chars().enumerate() {
        let w = c.width().unwrap_or(0);
        if used + w > width && used > 0 {
            starts.push(i);
            used = 0;
        }
        used += w;
    }
    starts
}

/// One screen row: adjacent same-style characters collapse into a span;
/// selected rows take the selection background across the full width.
fn build_row(
    cells: &[(char, Style)],
    matched: &[bool],
    selection: Option<Style>,
    hi: Style,
    width: usize,
) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut buf_style = Style::default();
    let mut used = 0usize;
    for (&(c, style), &is_match) in cells.iter().zip(matched) {
        let style = match (is_match, selection) {
            (true, _) => hi,
            (false, Some(sel)) => style.patch(sel),
            (false, None) => style,
        };
        if style != buf_style && !buf.is_empty() {
            spans.push(Span::styled(std::mem::take(&mut buf), buf_style));
        }
        buf_style = style;
        buf.push(c);
        used += c.width().unwrap_or(0);
    }
    if !buf.is_empty() {
        spans.push(Span::styled(buf, buf_style));
    }
    if let Some(sel) = selection {
        spans.push(Span::styled(" ".repeat(width.saturating_sub(used)), sel));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn doc(n: usize) -> Vec<Line<'static>> {
        (0..n).map(|i| Line::from(format!("line {i}"))).collect()
    }

    fn draw(pager: &Pager, lines: &[Line<'static>], w: u16, h: u16) -> String {
        let theme = Theme::catppuccin_mocha();
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| pager.render(f, f.area(), lines, true, &theme))
            .unwrap();
        let buf = term.backend().buffer().clone();
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn type_str(pager: &mut Pager, s: &str) {
        for c in s.chars() {
            pager.type_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
    }

    #[test]
    fn cursor_moves_and_view_follows() {
        let lines = doc(30);
        let mut p = Pager::default();
        draw(&p, &lines, 20, 5);
        for _ in 0..7 {
            assert!(p.handle(Action::MoveDown).consumed);
            draw(&p, &lines, 20, 5);
        }
        assert_eq!(p.cursor(), 7);
        let screen = draw(&p, &lines, 20, 5);
        assert!(
            screen.contains("line 7"),
            "cursor line off-screen: {screen}"
        );
        assert!(!screen.contains("line 2"), "view did not scroll: {screen}");

        p.handle(Action::GotoBottom);
        assert_eq!(p.cursor(), 29);
        assert!(draw(&p, &lines, 20, 5).contains("line 29"));
        // The stored offset is exact, so the very next `k` moves.
        p.handle(Action::MoveUp);
        assert_eq!(p.cursor(), 28);

        p.handle(Action::GotoTop);
        assert_eq!(p.cursor(), 0);
        p.handle(Action::MoveUp);
        assert_eq!(p.cursor(), 0);
        assert!(draw(&p, &lines, 20, 5).starts_with("line 0"));
    }

    #[test]
    fn moves_are_inert_before_first_render() {
        let mut p = Pager::default();
        assert!(p.handle(Action::MoveDown).consumed);
        assert!(p.handle(Action::GotoBottom).consumed);
        assert_eq!(p.cursor(), 0);
    }

    #[test]
    fn line_taller_than_viewport_scrolls_row_by_row() {
        // One 40-char line in a 10x3 pane wraps to 4 rows — more than fit.
        let long: String = ('a'..='z').chain('A'..='N').collect();
        let lines = vec![Line::from("head"), Line::from(long), Line::from("tail")];
        let mut p = Pager::default();
        draw(&p, &lines, 10, 3);
        p.handle(Action::MoveDown); // onto the long line
        assert_eq!(p.cursor(), 1);
        let mut seen_end = false;
        for _ in 0..6 {
            p.handle(Action::MoveDown);
            let screen = draw(&p, &lines, 10, 3);
            seen_end |= screen.contains("EFGHIJKLMN");
        }
        assert!(seen_end, "the tail rows of the long line were never shown");
        assert_eq!(p.cursor(), 2, "cursor should have moved on to `tail`");

        // Walking back up enters the long line at its last rows.
        p.handle(Action::MoveUp);
        assert_eq!(p.cursor(), 1);
        assert!(draw(&p, &lines, 10, 3).contains("EFGHIJKLMN"));
    }

    #[test]
    fn search_jumps_cycles_and_highlights() {
        let mut lines = doc(40);
        lines[12] = Line::from("needle here");
        lines[33] = Line::from("another NEEDLE");
        let mut p = Pager::default();
        draw(&p, &lines, 30, 6);

        assert!(p.handle(Action::StartSearch).consumed);
        assert!(p.search_active());
        type_str(&mut p, "needle");
        assert!(draw(&p, &lines, 30, 6).starts_with("/needle"));

        assert!(p.handle(Action::OpenSelected).consumed);
        assert!(!p.search_active());
        assert_eq!(p.cursor(), 12);

        p.handle(Action::NextMatch);
        assert_eq!(p.cursor(), 33, "case-insensitive match");
        p.handle(Action::NextMatch);
        assert_eq!(p.cursor(), 12, "wraps around");
        p.handle(Action::PrevMatch);
        assert_eq!(p.cursor(), 33);

        // The committed query stays visible with a position readout, and the
        // match cells carry the highlight background.
        let theme = Theme::catppuccin_mocha();
        let mut term = Terminal::new(TestBackend::new(30, 6)).unwrap();
        term.draw(|f| p.render(f, f.area(), &lines, true, &theme))
            .unwrap();
        let buf = term.backend().buffer().clone();
        let bar: String = (0..30).map(|x| buf[(x, 0)].symbol().to_string()).collect();
        assert!(bar.contains("/needle") && bar.contains("2/2"), "bar: {bar}");
        let highlighted = (0..6u16).any(|y| (0..30u16).any(|x| buf[(x, y)].bg == theme.favorite));
        assert!(highlighted, "no cell carries the match highlight");
    }

    #[test]
    fn search_finds_a_match_deep_inside_a_tall_line() {
        let tall = format!("{}TARGET", "x".repeat(92));
        let lines = vec![Line::from("first"), Line::from(tall)];
        let mut p = Pager::default();
        draw(&p, &lines, 10, 4);
        p.handle(Action::StartSearch);
        type_str(&mut p, "target");
        p.handle(Action::OpenSelected);
        assert_eq!(p.cursor(), 1);
        let screen = draw(&p, &lines, 10, 4);
        assert!(
            screen.contains("TARGET"),
            "match row not on screen: {screen}"
        );
    }

    #[test]
    fn search_without_hits_reports_and_keeps_cursor() {
        let lines = doc(5);
        let mut p = Pager::default();
        draw(&p, &lines, 20, 5);
        p.handle(Action::MoveDown);
        p.handle(Action::StartSearch);
        type_str(&mut p, "zzz");
        let out = p.handle(Action::OpenSelected);
        assert!(out.consumed);
        assert_eq!(out.status.as_deref(), Some("no match for /zzz"));
        assert_eq!(p.cursor(), 1);
        // No query at all: `n` is swallowed silently.
        let mut q = Pager::default();
        assert_eq!(q.handle(Action::NextMatch), Outcome::consumed());
    }

    #[test]
    fn visual_selection_yanks_the_spanned_lines() {
        let lines = doc(10);
        let mut p = Pager::default();
        draw(&p, &lines, 20, 8);
        assert_eq!(p.selection_text(), None);
        p.handle(Action::MoveDown);
        p.handle(Action::MoveDown);
        assert!(p.handle(Action::ToggleVisualLine).consumed);
        p.handle(Action::MoveDown);
        p.handle(Action::MoveDown);
        assert_eq!(
            p.selection_text().as_deref(),
            Some("line 2\nline 3\nline 4")
        );
        // Selecting upwards from the anchor works the same.
        for _ in 0..4 {
            p.handle(Action::MoveUp);
        }
        assert_eq!(
            p.selection_text().as_deref(),
            Some("line 0\nline 1\nline 2")
        );
        p.clear_selection();
        assert_eq!(p.selection_text(), None);
    }

    #[test]
    fn esc_peels_one_layer_at_a_time() {
        let lines = doc(10);
        let mut p = Pager::default();
        draw(&p, &lines, 20, 8);

        // Search box open → Esc closes it and drops the half-typed query.
        p.handle(Action::StartSearch);
        type_str(&mut p, "line");
        assert!(p.handle(Action::Back).consumed);
        assert!(!p.search_active());
        assert!(!draw(&p, &lines, 20, 8).contains("/line"));

        // Committed query + selection → selection first, then the query,
        // then Back is finally left for the view.
        p.handle(Action::StartSearch);
        type_str(&mut p, "line");
        p.handle(Action::OpenSelected);
        p.handle(Action::ToggleVisualLine);
        assert!(p.handle(Action::Back).consumed);
        assert_eq!(p.selection_text(), None);
        assert!(draw(&p, &lines, 20, 8).contains("/line"));
        assert!(p.handle(Action::Back).consumed);
        assert!(!draw(&p, &lines, 20, 8).contains("/line"));
        assert!(!p.handle(Action::Back).consumed);
    }

    #[test]
    fn typing_keys_are_not_actions_while_search_is_open() {
        let mut p = Pager::default();
        p.handle(Action::StartSearch);
        // The event loop maps printable keys to Noop while an input has
        // focus; anything else that slips through must not be swallowed.
        assert!(!p.handle(Action::Yank).consumed);
        assert!(!p.handle(Action::ToggleVisualLine).consumed);
    }

    #[test]
    fn selected_rows_fill_the_full_width() {
        let lines = doc(3);
        let p = Pager::default();
        let theme = Theme::catppuccin_mocha();
        let mut term = Terminal::new(TestBackend::new(20, 3)).unwrap();
        term.draw(|f| p.render(f, f.area(), &lines, true, &theme))
            .unwrap();
        let buf = term.backend().buffer().clone();
        assert!((0..20u16).all(|x| buf[(x, 0)].bg == theme.selection_bg));
        assert!((0..20u16).all(|x| buf[(x, 1)].bg != theme.selection_bg));
    }

    #[test]
    fn tabs_and_control_chars_do_not_break_wrapping() {
        let lines = vec![Line::from("a\tb\r"), Line::from("")];
        let p = Pager::default();
        let screen = draw(&p, &lines, 20, 3);
        assert!(screen.starts_with("a    b"), "got: {screen:?}");
        assert_eq!(row_starts("", 5), vec![0]);
        assert_eq!(row_starts("abcdefg", 3), vec![0, 3, 6]);
        // Wide glyphs wrap on display columns, not char count.
        assert_eq!(row_starts("日本語", 4), vec![0, 2]);
    }

    #[test]
    fn find_matches_returns_case_insensitive_byte_ranges() {
        assert_eq!(
            find_matches("Foo foo FOO", "foo"),
            vec![(0, 3), (4, 7), (8, 11)]
        );
        assert_eq!(find_matches("aaa", "aa"), vec![(0, 2)]);
        assert!(find_matches("abc", "").is_empty());
    }

    #[test]
    fn gutter_numbers_lines_once_and_goto_jumps() {
        // A long second line wraps: its number appears on its first row only.
        let mut lines = doc(120);
        lines[1] = Line::from("w".repeat(60));
        let mut p = Pager::default();
        let screen = draw(&p, &lines, 40, 6);
        let rows: Vec<&str> = screen.lines().collect();
        assert!(rows[0].starts_with("  1 line 0"), "{rows:?}");
        assert!(rows[1].starts_with("  2 wwww"), "{rows:?}");
        assert!(rows[2].starts_with("    wwww"), "wrapped row is unnumbered");
        assert!(rows[3].starts_with("  3 line 2"), "{rows:?}");
        assert_eq!(p.line_count(), 120);

        // `:100` — 0-based index 99 — lands the cursor and scrolls it in.
        p.goto(99);
        assert_eq!(p.cursor(), 99);
        assert!(draw(&p, &lines, 40, 6).contains("100 line 99"));
        // Out-of-range input is the caller's to refuse; goto itself clamps.
        p.goto(5000);
        assert_eq!(p.cursor(), 119);
        // The numbers are not part of the text: yank stays clean.
        p.handle(Action::ToggleVisualLine);
        assert_eq!(p.selection_text().as_deref(), Some("line 119"));
    }
}
