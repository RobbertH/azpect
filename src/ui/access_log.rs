//! State and keys shared by the access-log views (Key Vault, storage,
//! container registry): a newest-first table of audit rows fetched from Log
//! Analytics under a query scope (window / item / exclude-me), paged older on
//! demand and narrowed client-side by operation.
//!
//! Each service keeps its own row type, columns and empty states; everything
//! that does not depend on the row's shape lives here once.

use std::cell::Cell;

use chrono::{DateTime, Utc};
use tui_input::Input;

use crate::azure::key_vault_logs::{AccessPage, AccessRow, AccessWindow, SelfIdentity};
use crate::ui::events::Action;
use crate::ui::state::{AppState, View};
use crate::ui::theme::Theme;
use crate::ui::views;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

const HALF_PAGE: usize = 10;

/// One access-log view's state. `E` is the service's row type, `S` what the
/// query can be scoped to (a container / repository name, a vault item).
#[derive(Clone)]
pub struct AccessLog<E, S> {
    /// Fetched rows for the pinned resource under the *current* query scope
    /// (window / item / exclude-me). Dropped whenever that scope changes —
    /// the scope is part of the query, not a client-side filter.
    pub events: Option<Vec<E>>,
    pub pending: bool,
    pub error: Option<String>,
    pub cursor: usize,
    /// Persisted table scroll offset — see `ListNav::view_top`.
    pub view_top: Cell<usize>,
    /// Monotonic fetch-scope token, same idea as `LogsCache::generation`: a
    /// landing page whose generation is stale is discarded, so rapid filter
    /// toggles stay deterministic.
    pub generation: u64,
    /// Query time window; `0`/`1`/`7` keys plus a free-form custom entry
    /// (`t`, e.g. "6m" / "1y").
    pub window: AccessWindow,
    /// Server-side "exclude me" (your UPN / sign-in IP from the token
    /// claims). Toggled with `m`.
    pub exclude_self: bool,
    /// Who the current page actually hid (returned by the fetch), for the
    /// header chip.
    pub hidden: Option<SelfIdentity>,
    /// Scope the query to one item — set when the view was opened with `l`
    /// on an item row rather than on its parent.
    pub scope: Option<S>,
    /// Client-side operation filter, cycled with Tab / Shift+Tab through the
    /// distinct operations in the fetched page.
    pub operation: Option<String>,
    /// The page came back at the row cap — older rows in the window exist.
    pub truncated: bool,
    /// An *older-than* page is in flight (scroll-past-bottom fetch). Distinct
    /// from `pending` so the body doesn't wipe back to "loading" while
    /// appending — mirrors `LogsCache::loading_more`.
    pub loading_more: bool,
    /// Set when the cursor pushes past the last row and the window has more;
    /// drained by `after_action`, which spawns the older-than fetch (view
    /// handlers can't spawn tasks).
    pub fetch_older: bool,
    /// Where Esc should land: the view `l` was pressed in.
    pub return_view: Option<View>,
    /// Free-form custom-window input (`t`), e.g. "6m". While active, raw
    /// keystrokes flow into it; Enter parses + applies, Esc cancels.
    pub window_input: Input,
    pub window_input_active: bool,
}

impl<E, S> Default for AccessLog<E, S> {
    fn default() -> Self {
        Self {
            events: None,
            pending: false,
            error: None,
            cursor: 0,
            view_top: Cell::new(0),
            generation: 0,
            window: AccessWindow::default(),
            exclude_self: false,
            hidden: None,
            scope: None,
            operation: None,
            truncated: false,
            loading_more: false,
            fetch_older: false,
            return_view: None,
            window_input: Input::default(),
            window_input_active: false,
        }
    }
}

impl<E: AccessRow, S> AccessLog<E, S> {
    /// Rows with the client-side `operation` filter applied — what the table
    /// (and its cursor) indexes into.
    pub fn visible(&self) -> Vec<&E> {
        match self.events.as_ref() {
            Some(rows) => rows
                .iter()
                .filter(|e| {
                    self.operation
                        .as_deref()
                        .is_none_or(|op| e.operation() == op)
                })
                .collect(),
            None => Vec::new(),
        }
    }

    /// Distinct operations in the fetched page, sorted — the Tab cycle order
    /// for the operation filter.
    pub fn operations(&self) -> Vec<String> {
        let mut ops: Vec<String> = self
            .events
            .iter()
            .flatten()
            .map(|e| e.operation().to_string())
            .collect();
        ops.sort();
        ops.dedup();
        ops
    }

    /// Reset the view for entering it fresh on the pinned resource, scoped to
    /// `scope` when opened from an item row. The window and exclude-me choice
    /// carry over.
    pub fn enter(&mut self, scope: Option<S>, return_view: View) {
        self.events = None;
        self.error = None;
        self.pending = false;
        self.cursor = 0;
        self.view_top.set(0);
        self.scope = scope;
        self.operation = None;
        self.truncated = false;
        self.loading_more = false;
        self.fetch_older = false;
        self.return_view = Some(return_view);
        self.window_input.reset();
        self.window_input_active = false;
        self.generation = self.generation.wrapping_add(1);
    }

    /// The query scope changed: drop the buffer and orphan any fetch in
    /// flight, so the next load runs under a fresh generation.
    pub fn invalidate_fetch(&mut self) {
        self.events = None;
        self.error = None;
        self.hidden = None;
        self.truncated = false;
        self.loading_more = false;
        self.fetch_older = false;
        self.cursor = 0;
        self.view_top.set(0);
        self.operation = None;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Ask for the page older than the loaded buffer, if the window has more
    /// and no fetch is already running.
    fn request_older_page(&mut self) {
        if self.truncated && !self.loading_more && !self.pending && self.events.is_some() {
            self.fetch_older = true;
        }
    }

    fn set_window(&mut self, window: AccessWindow) {
        if self.window != window {
            self.window = window;
            self.invalidate_fetch();
        }
    }

    /// Cycle the client-side operation filter: all → op₁ → op₂ → … → all, in
    /// the sorted order of operations present in the fetched page.
    fn cycle_operation(&mut self, direction: i32) {
        let ops = self.operations();
        if ops.is_empty() {
            return;
        }
        let all = ops.len() as i32;
        let next = match self.operation.as_deref() {
            None => Some((all + direction).rem_euclid(all + 1)),
            Some(current) => ops
                .iter()
                .position(|o| o == current)
                .map(|i| (i as i32 + direction).rem_euclid(all + 1)),
        };
        self.operation = match next {
            Some(n) if n != all => Some(ops[n as usize].clone()),
            _ => None,
        };
        self.cursor = 0;
        self.view_top.set(0);
    }

    /// Start the scroll-past-bottom fetch: the timestamp the older page must
    /// precede (the buffer's oldest row), or `None` when the window is
    /// exhausted or a fetch is already running. Runs under the current
    /// generation — it extends, not replaces, the buffer; any scope change
    /// bumps the generation and orphans it.
    pub fn begin_older_page(&mut self) -> Option<DateTime<Utc>> {
        if self.pending || self.loading_more || !self.truncated {
            return None;
        }
        let oldest = self.events.as_ref()?.last()?.ts();
        self.loading_more = true;
        Some(oldest)
    }

    /// Land one fetched page. Returns the error to show as a status hint when
    /// an *older* page failed — that must not blank the rows already on
    /// screen (the body renders `error` instead of the table); the next push
    /// past the bottom retries.
    ///
    /// A page fetched under an older query scope (window / item / exclude-me
    /// changed while it was in flight) no longer describes what the header
    /// claims — it is dropped; the fetch for the current generation owns the
    /// pending flag.
    pub fn land_page(
        &mut self,
        generation: u64,
        append: bool,
        result: Result<AccessPage<E>, String>,
    ) -> Option<String> {
        if generation != self.generation {
            return None;
        }
        self.pending = false;
        self.loading_more = false;
        match result {
            Ok(page) => {
                self.error = None;
                self.truncated = page.truncated;
                if append {
                    // Older-than page: extend, keep the cursor where the user
                    // was scrolling.
                    self.events.get_or_insert_with(Vec::new).extend(page.events);
                } else {
                    self.hidden = page.hidden;
                    self.events = Some(page.events);
                    self.cursor = 0;
                    self.view_top.set(0);
                }
                None
            }
            Err(e) if append => Some(format!("couldn't load older rows: {e}")),
            Err(e) => {
                self.error = Some(e);
                None
            }
        }
    }
}

/// The keys every access-log view shares. `log` picks the view's state out of
/// `AppState`; `home` is where Esc lands when no origin was recorded.
pub fn handle<E: AccessRow, S>(
    action: Action,
    state: &mut AppState,
    log: fn(&mut AppState) -> &mut AccessLog<E, S>,
    home: View,
) -> bool {
    // Custom-window input focus: raw keys flow into the input via app.rs;
    // only Enter (apply) and Esc (cancel) land here as actions.
    if log(state).window_input_active {
        match action {
            Action::Back => {
                let l = log(state);
                l.window_input_active = false;
                l.window_input.reset();
                return true;
            }
            Action::OpenSelected => {
                let raw = log(state).window_input.value().to_string();
                match AccessWindow::parse(&raw) {
                    Some(window) => {
                        let l = log(state);
                        l.window_input_active = false;
                        l.window_input.reset();
                        l.set_window(window);
                    }
                    None => {
                        state
                            .set_status(format!("can't parse \"{raw}\" — try 12h, 30d, 6m, or 1y"));
                    }
                }
                return true;
            }
            _ => return false,
        }
    }

    let l = log(state);
    let len = l.visible().len();
    match action {
        Action::MoveDown => {
            if len > 0 {
                // Already on the last row: ask for the older-than page
                // (drained by `after_action` — handlers can't spawn).
                if l.cursor + 1 >= len {
                    l.request_older_page();
                }
                l.cursor = (l.cursor + 1).min(len - 1);
            }
        }
        Action::MoveUp => l.cursor = l.cursor.saturating_sub(1),
        Action::HalfPageDown => {
            if len > 0 {
                if l.cursor + HALF_PAGE >= len {
                    l.request_older_page();
                }
                l.cursor = (l.cursor + HALF_PAGE).min(len - 1);
            }
        }
        Action::HalfPageUp => l.cursor = l.cursor.saturating_sub(HALF_PAGE),
        Action::GotoTop => l.cursor = 0,
        Action::GotoBottom => {
            l.cursor = len.saturating_sub(1);
            l.request_older_page();
        }
        Action::SetWindowHour => l.set_window(AccessWindow::Hour),
        Action::SetWindowDay => l.set_window(AccessWindow::Day),
        Action::SetWindowWeek => l.set_window(AccessWindow::Week),
        Action::SetCustomWindow => {
            l.window_input.reset();
            l.window_input_active = true;
        }
        Action::ToggleExcludeSelf => {
            l.exclude_self = !l.exclude_self;
            l.invalidate_fetch();
        }
        Action::CycleSourceFilter => l.cycle_operation(1),
        Action::CycleSourceFilterBack => l.cycle_operation(-1),
        // Return to wherever `l` was pressed.
        Action::Back => {
            let view = l.return_view.take().unwrap_or(home);
            state.view = view;
        }
        _ => return false,
    }
    true
}

/// Draw the view's frame — the title with its row count, window and query
/// chips, plus the custom-window entry row while `t` has focus — and return
/// the area left for the body. `scope` labels the item the query is scoped to.
pub fn render_header<E: AccessRow, S>(
    frame: &mut Frame,
    area: Rect,
    log: &AccessLog<E, S>,
    scope: Option<String>,
    theme: &Theme,
) -> Rect {
    let fg = Style::default().fg(theme.fg);
    let muted = Style::default().fg(theme.muted);
    let accent = Style::default().fg(theme.accent);

    let mut title: Vec<Span> = vec![Span::styled(" access log ", fg)];
    if let Some(total) = log.events.as_ref().map(|e| e.len()) {
        let shown = log.visible().len();
        let count = if shown != total {
            format!("· {shown} of {total} rows ")
        } else {
            format!("· {total} rows ")
        };
        title.push(Span::styled(count, muted));
    }
    title.push(Span::styled(format!("· {} ", log.window.label()), fg));
    if log.loading_more {
        title.push(Span::styled("· loading older… ", muted));
    } else if log.truncated {
        title.push(Span::styled(
            "· scroll past bottom for older rows ",
            Style::default().fg(theme.degraded),
        ));
    }
    if let Some(scope) = scope {
        title.push(Span::styled(format!("· {scope} ✓ "), accent));
    }
    if let Some(op) = log.operation.as_deref() {
        title.push(Span::styled(format!("· op: {op} "), accent));
    }
    if log.exclude_self {
        let who = log
            .hidden
            .as_ref()
            .map(|h| h.label())
            .unwrap_or_else(|| "you".to_string());
        title.push(Span::styled(format!("· hiding {who} ✓ "), accent));
    }
    if log.pending && log.events.is_some() {
        title.push(Span::styled("· refreshing… ", muted));
    }
    let inner = views::titled_block(frame, area, title, theme);

    // Custom-window entry row, shown only while `t` has focus.
    if !log.window_input_active {
        return inner;
    }
    let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(inner);
    let input = Paragraph::new(Line::from(vec![
        Span::styled("window> ", accent),
        Span::styled(log.window_input.value(), fg),
        Span::styled("█", accent),
        Span::styled(
            "  (e.g. 12h, 30d, 6m, 1y — Enter applies, Esc cancels)",
            muted,
        ),
    ]));
    frame.render_widget(input, parts[0]);
    parts[1]
}

/// The key-hint footer, with the active window rung highlighted.
pub fn render_footer<E, S>(frame: &mut Frame, area: Rect, log: &AccessLog<E, S>, theme: &Theme) {
    let mut segments = vec![("j/k move".to_string(), false)];
    segments.extend(views::window_rung_segments(
        &log.window.label(),
        views::WINDOW_RUNGS,
        Some("t custom window"),
    ));
    for hint in [
        "m hide me",
        "Tab operation",
        "y yank",
        "r refresh",
        "Esc back",
        "? help",
    ] {
        segments.push((hint.to_string(), false));
    }
    frame.render_widget(Paragraph::new(views::footer_line(theme, &segments)), area);
}
