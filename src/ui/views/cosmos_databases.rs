//! Cosmos DB databases drill-in: lists SQL databases under the pinned
//! account in [`crate::ui::state::CosmosCache::selected_account`]. Enter on a
//! row pins the database name and opens [`View::CosmosContainers`].

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::{Cell, Row};
use ratatui::Frame;

use crate::ui::events::Action;
use crate::ui::list_nav::OWN_ID;
use crate::ui::state::{AppState, View};
use crate::ui::theme::Theme;

const FOOTER_HINT: &str =
    "j/k move  Enter containers  f fav  F favs-only  / filter  Esc back  r refresh  y yank name  ? help";

pub fn render(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(area);

    let nav = &state.cosmos.databases_nav;
    let total = state
        .cosmos
        .selected_account
        .as_ref()
        .and_then(|a| state.cosmos.databases.get(&a.id))
        .map(|v| v.len());
    let filtered = state
        .cosmos
        .selected_account
        .as_ref()
        .map(|a| state.cosmos.filtered_databases(&a.id, &state.config))
        .unwrap_or_default();
    let count_label = nav.count_label(total, filtered.len());
    let mut title_spans: Vec<Span> = vec![
        Span::styled(" databases ", Style::default().fg(theme.fg)),
        Span::styled(count_label, Style::default().fg(theme.muted)),
    ];
    nav.push_chips(&mut title_spans, theme);
    let inner = super::titled_block(frame, chunks[0], title_spans, theme);

    let body_area = nav.filter_box(frame, inner, theme);

    let Some(account) = state.cosmos.selected_account.as_ref() else {
        super::muted_line(frame, body_area, "no cosmos account selected.", theme);
        super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
        return;
    };

    if let Some(err) = state.cosmos.databases_error.get(&account.id) {
        super::error_body(frame, body_area, err, theme);
        super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
        return;
    }

    let databases = state.cosmos.databases.get(&account.id);
    let loading = state.cosmos.databases_pending.contains(&account.id);
    match databases {
        None if loading => {
            super::muted_line(frame, body_area, "loading databases …", theme);
        }
        None => {
            super::muted_line(frame, body_area, "press r to load databases.", theme);
        }
        Some(rows) if rows.is_empty() => {
            super::muted_line(frame, body_area, "no databases in this account.", theme);
        }
        Some(_) if filtered.is_empty() => {
            super::muted_line(frame, body_area, nav.empty_note("databases"), theme);
        }
        Some(_) => {
            let widths = [Constraint::Min(20)];
            let header_row = Row::new(vec!["DATABASE"]).style(theme.table_header());

            let body_rows: Vec<Row> = filtered
                .iter()
                .map(|d| {
                    Row::new(vec![
                        Cell::from(d.name.as_str()).style(Style::default().fg(theme.fg))
                    ])
                })
                .collect();

            // Offset persisted across frames so the window only scrolls when the
            // cursor pushes against an edge (ratatui reconciles it during render).
            crate::ui::rows::render_list(
                frame,
                body_area,
                header_row,
                body_rows,
                widths,
                nav.rows(&filtered, OWN_ID, &state.config),
                state,
                theme,
            );
        }
    }

    super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
}

pub fn handle(action: Action, state: &mut AppState) -> bool {
    let Some(account_id) = state.cosmos.selected_account.as_ref().map(|a| a.id.clone()) else {
        return false;
    };

    let filtered = state.cosmos.filtered_databases(&account_id, &state.config);
    let at = state.cosmos.databases_nav.at(&filtered, OWN_ID);
    if let Some(consumed) = state
        .cosmos
        .databases_nav
        .handle(action, at, &mut state.config)
    {
        return consumed;
    }

    match action {
        Action::OpenSelected => {
            let db = state
                .cosmos
                .filtered_databases(&account_id, &state.config)
                .get(state.cosmos.databases_nav.cursor)
                .map(|d| d.name.clone());
            if let Some(name) = db {
                state.cosmos.selected_database = Some(name);
                state.cosmos.containers_nav.reset();
                state.view = View::CosmosContainers;
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::azure::cosmos::{CosmosAccount, CosmosDatabase};
    use crate::config::Config;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn account_fixture() -> CosmosAccount {
        CosmosAccount {
            id: "/subs/x/rg/y/da/acc".into(),
            name: "acc".into(),
            resource_group: "rg".into(),
            subscription_id: "sub".into(),
            location: "westeurope".into(),
            kind: Some("GlobalDocumentDB".into()),
            document_endpoint: Some("https://acc.documents.azure.com:443/".into()),
            capabilities: vec!["enableserverless".into()],
            is_serverless: true,
            public_network_access: Some("Enabled".into()),
            created_at: None,
        }
    }

    fn fixture() -> AppState {
        let mut state = AppState::new(Config::default());
        state.view = View::CosmosDatabases;
        state.cosmos.selected_account = Some(account_fixture());
        state
    }

    fn db(name: &str) -> CosmosDatabase {
        CosmosDatabase {
            id: format!("/subs/x/rg/y/da/acc/sqlDatabases/{name}"),
            name: name.into(),
        }
    }

    #[test]
    fn renders_databases() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state.cosmos.databases.insert(
            "/subs/x/rg/y/da/acc".into(),
            vec![db("orders"), db("users")],
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("orders"));
        assert!(buf.contains("users"));
    }

    #[test]
    fn enter_pins_database_and_drills_in() {
        let mut state = fixture();
        state
            .cosmos
            .databases
            .insert("/subs/x/rg/y/da/acc".into(), vec![db("orders")]);
        assert!(handle(Action::OpenSelected, &mut state));
        assert_eq!(state.view, View::CosmosContainers);
        assert_eq!(state.cosmos.selected_database.as_deref(), Some("orders"));
    }
}
