//! Top-level Cosmos DB mode entry view: lists SQL/Core API accounts visible
//! to the current subscription scope. Pressing Enter on a row pins the
//! account into `state.cosmos.selected_account` and opens
//! [`View::CosmosDatabases`].

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::{Cell, Row};
use ratatui::Frame;

use super::{name_col_width, truncate_ellipsis};
use crate::azure::cosmos::CosmosAccount;
use crate::ui::events::Action;
use crate::ui::state::{subscription_display_name, AppState, View};
use crate::ui::theme::Theme;

const FOOTER_HINT: &str =
    "j/k move  Enter databases  / filter  Esc back  r refresh  y yank id  ? help";

pub fn render(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(area);

    let filter_value = state.cosmos.accounts_nav.filter.value();
    let filter_active = state.cosmos.accounts_nav.filter_active;
    let total = state.cosmos.accounts.as_ref().map(|v| v.len());
    let filtered = state.cosmos.filtered_accounts();
    let count_label = super::count_label(total, filtered.len(), filter_value);
    let mut title_spans: Vec<Span> = vec![
        Span::styled(" cosmos db (sql/core) ", Style::default().fg(theme.fg)),
        Span::styled(count_label, Style::default().fg(theme.muted)),
    ];
    super::push_filter_chip(&mut title_spans, filter_active, filter_value, theme);
    let inner = super::titled_block(frame, chunks[0], title_spans, theme);

    let body_area = super::filter_box(frame, inner, filter_active, filter_value, theme);

    if let Some(err) = state.cosmos.accounts_error.as_deref() {
        super::error_body(frame, body_area, err, theme);
        super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
        return;
    }

    match state.cosmos.accounts.as_deref() {
        None if state.cosmos.accounts_pending => {
            super::muted_line(frame, body_area, "loading cosmos accounts …", theme);
        }
        None => {
            super::muted_line(frame, body_area, "press r to load cosmos accounts.", theme);
        }
        Some([]) => {
            super::muted_line(
                frame,
                body_area,
                "No SQL/Core Cosmos accounts found in selected subscriptions.",
                theme,
            );
        }
        Some(_) if filtered.is_empty() => {
            super::muted_line(
                frame,
                body_area,
                "no cosmos accounts match the current filter.",
                theme,
            );
        }
        Some(_) => {
            let show_sub_cols = state.selected_subscription.is_none();

            // NAME absorbs the leftover width; on a narrow terminal it caps to
            // the budget and truncates with an ellipsis (see `build_row`) rather
            // than the table clipping it silently. `fixed_w` sums the Length()s
            // below — keep them in sync.
            let fixed_w: u16 = 11 + 10 + 22 + 10 + if show_sub_cols { 22 } else { 0 } + 14;
            let n_cols: u16 = if show_sub_cols { 7 } else { 6 };
            let longest = filtered
                .iter()
                .map(|a| a.name.chars().count() as u16)
                .max()
                .unwrap_or(0);
            let name_w = name_col_width(body_area.width, fixed_w, n_cols, longest);

            let mut widths: Vec<Constraint> = vec![
                Constraint::Length(name_w), // NAME
                Constraint::Length(11),     // MODE
                Constraint::Length(10),     // PUBLIC NET
                Constraint::Length(22),     // RG
                Constraint::Length(10),     // CREATED
            ];
            let mut headers: Vec<&'static str> =
                vec!["NAME", "MODE", "PUBLIC NET", "RESOURCE GROUP", "CREATED"];
            if show_sub_cols {
                widths.push(Constraint::Length(22));
                headers.push("SUB NAME");
            }
            widths.push(Constraint::Length(14)); // LOCATION
            headers.push("LOCATION");

            let header_row = Row::new(headers).style(theme.table_header());

            let cursor = state.cosmos.accounts_nav.cursor.min(filtered.len() - 1);
            let body_rows: Vec<Row> = filtered
                .iter()
                .map(|acc| build_row(acc, state, show_sub_cols, name_w, theme))
                .collect();

            // Offset persisted across frames so the window only scrolls when the
            // cursor pushes against an edge (ratatui reconciles it during render).
            crate::ui::rows::render_list(
                frame,
                body_area,
                header_row,
                body_rows,
                widths,
                crate::ui::rows::Rows {
                    cursor,
                    len: filtered.len(),
                    view_top: &state.cosmos.accounts_nav.view_top,
                },
                state,
                theme,
            );
        }
    }

    super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
}

fn build_row<'a>(
    acc: &'a CosmosAccount,
    state: &'a AppState,
    show_sub_cols: bool,
    name_w: u16,
    theme: &Theme,
) -> Row<'a> {
    let mode = if acc.is_serverless {
        Cell::from("Serverless").style(Style::default().fg(theme.fg))
    } else {
        Cell::from("Provisioned").style(Style::default().fg(theme.muted))
    };
    let public = match acc.public_network_access.as_deref() {
        Some("Disabled") => Cell::from("Disabled").style(Style::default().fg(theme.muted)),
        Some(s) => Cell::from(s.to_string()).style(Style::default().fg(theme.fg)),
        None => Cell::from("?").style(Style::default().fg(theme.muted)),
    };
    let mut cells: Vec<Cell> = vec![
        Cell::from(truncate_ellipsis(&acc.name, name_w as usize))
            .style(Style::default().fg(theme.fg)),
        mode,
        public,
        Cell::from(acc.resource_group.as_str()).style(Style::default().fg(theme.muted)),
        Cell::from(format_date(acc.created_at.as_ref())).style(Style::default().fg(theme.muted)),
    ];
    if show_sub_cols {
        cells.push(
            Cell::from(
                subscription_display_name(state, &acc.subscription_id)
                    .unwrap_or("")
                    .to_string(),
            )
            .style(Style::default().fg(theme.muted)),
        );
    }
    cells.push(Cell::from(acc.location.as_str()).style(Style::default().fg(theme.muted)));
    Row::new(cells)
}

fn format_date(dt: Option<&chrono::DateTime<chrono::Utc>>) -> String {
    match dt {
        Some(d) => d.format("%Y-%m-%d").to_string(),
        None => String::new(),
    }
}

pub fn handle(action: Action, state: &mut AppState) -> bool {
    let len = state.cosmos.filtered_accounts().len();

    if let Some(consumed) = state.cosmos.accounts_nav.filter_keys(action) {
        return consumed;
    }

    match action {
        _ if super::move_cursor(action, &mut state.cosmos.accounts_nav.cursor, len) => true,
        Action::StartSearch => {
            state.cosmos.accounts_nav.start_filter();
            true
        }
        Action::OpenSelected => {
            let account = state
                .cosmos
                .filtered_accounts()
                .get(state.cosmos.accounts_nav.cursor)
                .copied()
                .cloned();
            if let Some(account) = account {
                state.cosmos.selected_account = Some(account);
                state.cosmos.databases_nav.cursor = 0;
                state.cosmos.databases_nav.filter = tui_input::Input::default();
                state.view = View::CosmosDatabases;
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::azure::cosmos::CosmosAccount;
    use crate::config::Config;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn fixture() -> AppState {
        let mut state = AppState::new(Config::default());
        state.view = View::CosmosAccounts;
        state
    }

    fn account(name: &str) -> CosmosAccount {
        CosmosAccount {
            id: format!(
                "/subscriptions/sub/resourceGroups/rg/providers/Microsoft.DocumentDB/databaseAccounts/{name}",
            ),
            name: name.into(),
            resource_group: "rg".into(),
            subscription_id: "sub".into(),
            location: "westeurope".into(),
            kind: Some("GlobalDocumentDB".into()),
            document_endpoint: Some(format!("https://{name}.documents.azure.com:443/")),
            capabilities: vec!["enableserverless".into()],
            is_serverless: true,
            public_network_access: Some("Enabled".into()),
            created_at: None,
        }
    }

    #[test]
    fn renders_loading_state() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(140, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state.cosmos.accounts_pending = true;
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("loading cosmos accounts"));
    }

    #[test]
    fn renders_account_row_with_serverless_mode() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(180, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state.cosmos.accounts = Some(vec![account("acc")]);
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("acc"), "name should render");
        assert!(buf.contains("Serverless"), "mode should render");
    }

    #[test]
    fn enter_pins_account_and_drills_in() {
        let mut state = fixture();
        state.cosmos.accounts = Some(vec![account("acc")]);
        assert!(handle(Action::OpenSelected, &mut state));
        assert_eq!(state.view, View::CosmosDatabases);
        assert_eq!(
            state
                .cosmos
                .selected_account
                .as_ref()
                .map(|a| a.name.as_str()),
            Some("acc")
        );
    }
}
