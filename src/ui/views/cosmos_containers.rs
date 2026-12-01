//! Cosmos DB containers drill-in: lists SQL containers (collections) under
//! the pinned `{account, database}`. Enter on a row pins the container name
//! and opens [`View::CosmosItem`].

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::Span;
use ratatui::widgets::{Cell, Row};
use ratatui::Frame;

use super::storage_account_overview::human_count;
use super::{name_col_width, truncate_ellipsis};
use crate::azure::cosmos::CosmosContainer;
use crate::ui::events::Action;
use crate::ui::state::{AppState, CosmosCache, View};
use crate::ui::theme::Theme;

const FOOTER_HINT: &str =
    "j/k move  Enter items  / filter  Esc back  r refresh  y yank name  ? help";

pub fn render(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(area);

    let filter_value = state.cosmos.containers_nav.filter.value();
    let filter_active = state.cosmos.containers_nav.filter_active;
    let cache_key = state
        .cosmos
        .selected_account
        .as_ref()
        .zip(state.cosmos.selected_database.as_deref())
        .map(|(a, db)| CosmosCache::containers_key(&a.id, db));
    let total = cache_key
        .as_ref()
        .and_then(|k| state.cosmos.containers.get(k))
        .map(|v| v.len());
    let filtered: Vec<&CosmosContainer> = match (
        state.cosmos.selected_account.as_ref(),
        state.cosmos.selected_database.as_deref(),
    ) {
        (Some(a), Some(db)) => state.cosmos.filtered_containers(&a.id, db),
        _ => Vec::new(),
    };
    let count_label = super::count_label(total, filtered.len(), filter_value);
    let mut title_spans: Vec<Span> = vec![
        Span::styled(" containers ", Style::default().fg(theme.fg)),
        Span::styled(count_label, Style::default().fg(theme.muted)),
    ];
    super::push_filter_chip(&mut title_spans, filter_active, filter_value, theme);
    let inner = super::titled_block(frame, chunks[0], title_spans, theme);

    let body_area = super::filter_box(frame, inner, filter_active, filter_value, theme);

    let Some(key) = cache_key else {
        super::muted_line(frame, body_area, "no database selected.", theme);
        super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
        return;
    };

    if let Some(err) = state.cosmos.containers_error.get(&key) {
        super::error_body(frame, body_area, err, theme);
        super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
        return;
    }

    let containers = state.cosmos.containers.get(&key);
    let loading = state.cosmos.containers_pending.contains(&key);
    match containers {
        None if loading => {
            super::muted_line(frame, body_area, "loading containers …", theme);
        }
        None => {
            super::muted_line(frame, body_area, "press r to load containers.", theme);
        }
        Some(rows) if rows.is_empty() => {
            super::muted_line(frame, body_area, "no containers in this database.", theme);
        }
        Some(_) if filtered.is_empty() => {
            super::muted_line(
                frame,
                body_area,
                "no containers match the current filter.",
                theme,
            );
        }
        Some(_) => {
            // CONTAINER absorbs the leftover width; on a narrow terminal it
            // caps to the budget and truncates with an ellipsis rather than
            // pushing the partition-key/TTL columns off-screen. `fixed_w` sums
            // the non-NAME widths below (the Min(20) counts its minimum); keep
            // the two in sync. Floor at 9 so the "CONTAINER" header always
            // reads.
            let fixed_w: u16 = 9 + 20 + 7 + 10 + 8;
            let longest = filtered
                .iter()
                .map(|c| c.name.chars().count() as u16)
                .max()
                .unwrap_or(0);
            let name_w = name_col_width(body_area.width, fixed_w, 6, longest).max(9);

            let widths = [
                Constraint::Length(name_w), // NAME
                Constraint::Length(9),      // ITEMS
                Constraint::Min(20),        // PARTITION KEY
                Constraint::Length(7),      // PK KIND
                Constraint::Length(10),     // INDEXING
                Constraint::Length(8),      // TTL
            ];
            let header_row = Row::new(vec![
                "CONTAINER",
                "ITEMS",
                "PARTITION KEY",
                "PK KIND",
                "INDEXING",
                "TTL",
            ])
            .style(theme.table_header());

            let body_rows: Vec<Row> = filtered
                .iter()
                .map(|c| {
                    let pk = if c.partition_key_paths.is_empty() {
                        "—".to_string()
                    } else {
                        c.partition_key_paths.join(", ")
                    };
                    let pk_kind = c.partition_key_kind.as_deref().unwrap_or("—").to_string();
                    let indexing = c.indexing_mode.as_deref().unwrap_or("—").to_string();
                    let ttl = format_ttl(c.default_ttl);
                    Row::new(vec![
                        Cell::from(truncate_ellipsis(&c.name, name_w as usize))
                            .style(Style::default().fg(theme.fg)),
                        item_count_cell(state, &c.name, theme),
                        Cell::from(pk).style(Style::default().fg(theme.muted)),
                        Cell::from(pk_kind).style(Style::default().fg(theme.muted)),
                        Cell::from(indexing).style(Style::default().fg(theme.muted)),
                        Cell::from(ttl).style(Style::default().fg(theme.muted)),
                    ])
                })
                .collect();

            let cursor = state.cosmos.containers_nav.cursor.min(filtered.len() - 1);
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
                    view_top: &state.cosmos.containers_nav.view_top,
                },
                state,
                theme,
            );
        }
    }

    super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
}

/// ITEMS cell: the document count once loaded, `…` while in flight, `—` when
/// it couldn't be read (typically no data-plane role on the account).
fn item_count_cell<'a>(state: &AppState, coll: &str, theme: &Theme) -> Cell<'a> {
    let (Some(acc), Some(db)) = (
        state.cosmos.selected_account.as_ref(),
        state.cosmos.selected_database.as_deref(),
    ) else {
        return Cell::from("");
    };
    let key = CosmosCache::items_key(&acc.id, db, coll);
    match state.cosmos.item_counts.get(&key) {
        Some(Ok(n)) => Cell::from(human_count(*n)).style(Style::default().fg(theme.fg)),
        Some(Err(_)) => Cell::from("—").style(Style::default().fg(theme.muted)),
        None if state.cosmos.item_counts_pending.contains(&key) => {
            Cell::from("…").style(Style::default().fg(theme.muted))
        }
        None => Cell::from("").style(Style::default().fg(theme.muted)),
    }
}

/// Cosmos defaultTtl semantics: `None` / 0 = TTL disabled, `-1` = enabled but
/// no default per-item expiry (items only expire when they set `ttl`),
/// positive = seconds-until-expiry default.
fn format_ttl(ttl: Option<i64>) -> String {
    match ttl {
        None | Some(0) => "off".to_string(),
        Some(-1) => "on".to_string(),
        Some(s) => format!("{s}s"),
    }
}

pub fn handle(action: Action, state: &mut AppState) -> bool {
    let Some((account_id, db)) = state
        .cosmos
        .selected_account
        .as_ref()
        .map(|a| a.id.clone())
        .zip(state.cosmos.selected_database.clone())
    else {
        return false;
    };
    let len = state.cosmos.filtered_containers(&account_id, &db).len();

    if let Some(consumed) = state.cosmos.containers_nav.filter_keys(action) {
        return consumed;
    }

    match action {
        _ if super::move_cursor(action, &mut state.cosmos.containers_nav.cursor, len) => true,
        Action::StartSearch => {
            state.cosmos.containers_nav.start_filter();
            true
        }
        Action::OpenSelected => {
            let coll = state
                .cosmos
                .filtered_containers(&account_id, &db)
                .get(state.cosmos.containers_nav.cursor)
                .map(|c| c.name.clone());
            if let Some(name) = coll {
                state.cosmos.selected_container = Some(name);
                state.cosmos.items_scroll = 0;
                state.cosmos.items_filter.reset();
                state.cosmos.items_filter_active = false;
                state.view = View::CosmosItem;
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::azure::cosmos::{CosmosAccount, CosmosContainer};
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
            capabilities: Vec::new(),
            is_serverless: false,
            public_network_access: Some("Enabled".into()),
            created_at: None,
        }
    }

    fn fixture() -> AppState {
        let mut state = AppState::new(Config::default());
        state.view = View::CosmosContainers;
        state.cosmos.selected_account = Some(account_fixture());
        state.cosmos.selected_database = Some("orders".into());
        state
    }

    fn container(name: &str) -> CosmosContainer {
        CosmosContainer {
            id: format!("/subs/x/rg/y/da/acc/sqlDatabases/orders/containers/{name}"),
            name: name.into(),
            partition_key_paths: vec!["/userId".into()],
            partition_key_kind: Some("Hash".into()),
            default_ttl: Some(3600),
            indexing_mode: Some("consistent".into()),
        }
    }

    #[test]
    fn renders_containers_with_partition_key_and_ttl() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        let key = CosmosCache::containers_key("/subs/x/rg/y/da/acc", "orders");
        state
            .cosmos
            .containers
            .insert(key, vec![container("items")]);
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("items"));
        assert!(buf.contains("/userId"));
        assert!(buf.contains("Hash"));
        assert!(buf.contains("consistent"));
        assert!(buf.contains("3600s"));
    }

    #[test]
    fn renders_item_count_column() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        let key = CosmosCache::containers_key("/subs/x/rg/y/da/acc", "orders");
        state
            .cosmos
            .containers
            .insert(key, vec![container("items"), container("denied")]);
        state.cosmos.item_counts.insert(
            CosmosCache::items_key("/subs/x/rg/y/da/acc", "orders", "items"),
            Ok(4_360),
        );
        state.cosmos.item_counts.insert(
            CosmosCache::items_key("/subs/x/rg/y/da/acc", "orders", "denied"),
            Err("403".into()),
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("ITEMS"));
        assert!(buf.contains("4.36 k"));
        assert!(buf.contains("—"));
    }

    #[test]
    fn enter_pins_container_and_drills_in() {
        let mut state = fixture();
        let key = CosmosCache::containers_key("/subs/x/rg/y/da/acc", "orders");
        state
            .cosmos
            .containers
            .insert(key, vec![container("items")]);
        assert!(handle(Action::OpenSelected, &mut state));
        assert_eq!(state.view, View::CosmosItem);
        assert_eq!(state.cosmos.selected_container.as_deref(), Some("items"));
    }

    #[test]
    fn formats_ttl_modes() {
        assert_eq!(format_ttl(None), "off");
        assert_eq!(format_ttl(Some(0)), "off");
        assert_eq!(format_ttl(Some(-1)), "on");
        assert_eq!(format_ttl(Some(86400)), "86400s");
    }
}
