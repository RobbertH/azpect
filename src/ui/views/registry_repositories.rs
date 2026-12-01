//! Container Registry repositories drill-in: lists Docker repositories
//! (image names) under the pinned registry in
//! [`crate::ui::state::RegistryCache::selected_registry`]. Enter on a row pins
//! the repository name and opens [`View::RegistryTags`].

#![allow(dead_code, unused_variables)]

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, Wrap};
use ratatui::Frame;

use super::detail::format_count;
use crate::azure::sql_audit::humanize_ago;
use crate::ui::events::Action;
use crate::ui::state::{AppState, View};
use crate::ui::theme::Theme;

const FOOTER_HINT: &str =
    "j/k move  Enter tags  l access log  / filter  Esc back  r refresh  y yank name  ? help";
const HALF_PAGE: usize = 10;

pub fn render(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(area);

    let filter_value = state.registry.repositories_filter.value();
    let filter_active = state.registry.repositories_filter_active;
    let total = state
        .registry
        .selected_registry
        .as_ref()
        .and_then(|r| state.registry.repositories.get(&r.id))
        .map(|v| v.len());
    let filtered = state
        .registry
        .selected_registry
        .as_ref()
        .map(|r| state.registry.filtered_repositories(&r.id))
        .unwrap_or_default();
    let count_label = match total {
        Some(t) if !filter_value.is_empty() => format!("· {} of {} ", filtered.len(), t),
        Some(t) => format!("· {t} "),
        None => String::new(),
    };
    let mut title_spans: Vec<Span> = vec![
        Span::styled(" repositories ", Style::default().fg(theme.fg)),
        Span::styled(count_label, Style::default().fg(theme.muted)),
    ];
    if filter_active || !filter_value.is_empty() {
        title_spans.push(Span::styled(
            format!("/{filter_value} "),
            Style::default().fg(theme.accent),
        ));
    }
    // Say why the activity columns are blank rather than leave bare dashes.
    if let Some(note) = state
        .registry
        .selected_registry
        .as_ref()
        .and_then(|r| activity_note(state, &r.id))
    {
        title_spans.push(Span::styled(note, Style::default().fg(theme.client_error)));
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border))
        .title(Line::from(title_spans));
    let inner = block.inner(chunks[0]);
    frame.render_widget(block, chunks[0]);

    let (search_area, body_area) = if filter_active {
        let parts = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(inner);
        (Some(parts[0]), parts[1])
    } else {
        (None, inner)
    };
    if let Some(sa) = search_area {
        let p = Paragraph::new(Line::from(vec![
            Span::styled("> ", Style::default().fg(theme.accent)),
            Span::styled(filter_value, Style::default().fg(theme.fg)),
            Span::styled("█", Style::default().fg(theme.accent)),
        ]));
        frame.render_widget(p, sa);
    }

    let Some(registry) = state.registry.selected_registry.as_ref() else {
        let p = Paragraph::new(Line::from(Span::styled(
            "no registry selected.",
            Style::default().fg(theme.muted),
        )));
        frame.render_widget(p, body_area);
        render_footer(frame, chunks[1], theme);
        return;
    };

    if let Some(err) = state.registry.repositories_error.get(&registry.id) {
        // `Text` keeps any line breaks from a pretty-printed JSON error body;
        // `wrap` folds long lines so nothing runs off the right edge.
        let p = Paragraph::new(Text::styled(
            format!("error: {err}"),
            Style::default().fg(theme.critical),
        ))
        .wrap(Wrap { trim: false });
        frame.render_widget(p, body_area);
        render_footer(frame, chunks[1], theme);
        return;
    }

    let repositories = state.registry.repositories.get(&registry.id);
    let loading = state.registry.repositories_pending.contains(&registry.id);
    match repositories {
        None if loading => {
            let p = Paragraph::new(Line::from(Span::styled(
                "loading repositories …",
                Style::default().fg(theme.muted),
            )));
            frame.render_widget(p, body_area);
        }
        None => {
            let p = Paragraph::new(Line::from(Span::styled(
                "press r to load repositories.",
                Style::default().fg(theme.muted),
            )));
            frame.render_widget(p, body_area);
        }
        Some(rows) if rows.is_empty() => {
            let p = Paragraph::new(Line::from(Span::styled(
                "no repositories in this registry.",
                Style::default().fg(theme.muted),
            )));
            frame.render_widget(p, body_area);
        }
        Some(_) if filtered.is_empty() => {
            let p = Paragraph::new(Line::from(Span::styled(
                "no repositories match the current filter.",
                Style::default().fg(theme.muted),
            )));
            frame.render_widget(p, body_area);
        }
        Some(_) => {
            // Activity columns come from one summarize over the registry's
            // logged events (see `RepoActivity`), over the same window as
            // the registries list's PULLS column.
            let window = state.registry.pulls_window().label();
            let widths = [
                Constraint::Min(20),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(9),
            ];
            let header_row = Row::new(vec![
                "REPOSITORY".to_string(),
                format!("PULLS {window}"),
                format!("PUSHES {window}"),
                "LAST PULL".to_string(),
            ])
            .style(
                Style::default()
                    .fg(theme.muted)
                    .add_modifier(Modifier::BOLD),
            );

            let now = chrono::Utc::now();
            let body_rows: Vec<Row> = filtered
                .iter()
                .map(|r| {
                    let mut cells =
                        vec![Cell::from(r.name.as_str()).style(Style::default().fg(theme.fg))];
                    cells.extend(activity_cells(state, &registry.id, &r.name, now, theme));
                    Row::new(cells)
                })
                .collect();

            let cursor = state.registry.repositories_cursor.min(filtered.len() - 1);
            let table = Table::new(body_rows, widths)
                .header(header_row)
                .row_highlight_style(theme.selection())
                .highlight_symbol("▍ ")
                .column_spacing(2);

            // Offset persisted across frames so the window only scrolls when the
            // cursor pushes against an edge (ratatui reconciles it during render).
            crate::ui::rows::render_table(
                frame,
                body_area,
                table,
                crate::ui::rows::Rows {
                    cursor,
                    len: filtered.len(),
                    view_top: &state.registry.repositories_view_top,
                },
                state,
                theme,
            );
        }
    }

    render_footer(frame, chunks[1], theme);
}

/// PULLS / PUSHES / LAST PULL for one repository. A repository missing from
/// a loaded map logged nothing in the window ("0"). But an entirely empty map
/// means the registry logged nothing at all, which is more likely a logging
/// gap than a quiet registry, so those cells stay "—" rather than "0".
fn activity_cells(
    state: &AppState,
    registry_id: &str,
    repo: &str,
    now: chrono::DateTime<chrono::Utc>,
    theme: &Theme,
) -> [Cell<'static>; 3] {
    let muted = Style::default().fg(theme.muted);
    let fg = Style::default().fg(theme.fg);
    let dash = || Cell::from("—").style(muted);
    let Some(map) = state.registry.repo_activity.get(registry_id) else {
        if state.registry.repo_activity_pending.contains(registry_id) {
            let dots = || Cell::from("…").style(muted);
            return [dots(), dots(), dots()];
        }
        return [dash(), dash(), dash()];
    };
    if map.is_empty() {
        return [dash(), dash(), dash()];
    }
    let a = map.get(repo).cloned().unwrap_or_default();
    let count = |n: u64| {
        if n == 0 {
            Cell::from("0").style(muted)
        } else {
            Cell::from(format_count(n as f64)).style(fg)
        }
    };
    let last = match a.last_pull {
        Some(ts) => Cell::from(humanize_ago(ts, now)).style(fg),
        None => dash(),
    };
    [count(a.pulls), count(a.pushes), last]
}

/// Title chip explaining blank activity columns, or `None` when they're fine.
fn activity_note(state: &AppState, registry_id: &str) -> Option<String> {
    let window = state.registry.pulls_window().label();
    if state.registry.repo_activity_error.contains_key(registry_id) {
        return Some("· pull counts unavailable (log query failed) ".to_string());
    }
    match state.registry.repo_activity.get(registry_id) {
        Some(map) if map.is_empty() => Some(format!(
            "· no pulls/pushes logged in {window}. Open l on the registry for possible causes "
        )),
        _ => None,
    }
}

fn render_footer(frame: &mut Frame, area: Rect, theme: &Theme) {
    let p = Paragraph::new(Line::from(Span::styled(
        FOOTER_HINT,
        Style::default().fg(theme.muted),
    )));
    frame.render_widget(p, area);
}

pub fn handle(action: Action, state: &mut AppState) -> bool {
    let Some(registry_id) = state
        .registry
        .selected_registry
        .as_ref()
        .map(|r| r.id.clone())
    else {
        return false;
    };
    let len = state.registry.filtered_repositories(&registry_id).len();

    // Esc clears the filter whether the box is still focused or it was
    // applied then defocused (Enter / Down); only a clear list lets Esc
    // fall through to navigation. Mirrors the resource list.
    if matches!(action, Action::Back)
        && (state.registry.repositories_filter_active
            || !state.registry.repositories_filter.value().is_empty())
    {
        state.registry.repositories_filter_active = false;
        state.registry.repositories_filter.reset();
        state.registry.repositories_cursor = 0;
        return true;
    }

    if state.registry.repositories_filter_active {
        match action {
            Action::OpenSelected => {
                state.registry.repositories_filter_active = false;
                return true;
            }
            Action::MoveDown => {
                state.registry.repositories_filter_active = false;
            }
            Action::MoveUp
            | Action::HalfPageDown
            | Action::HalfPageUp
            | Action::GotoTop
            | Action::GotoBottom => {}
            _ => return false,
        }
    }

    match action {
        Action::MoveDown => {
            if len > 0 {
                state.registry.repositories_cursor =
                    (state.registry.repositories_cursor + 1).min(len - 1);
            }
            true
        }
        Action::MoveUp => {
            state.registry.repositories_cursor =
                state.registry.repositories_cursor.saturating_sub(1);
            true
        }
        Action::HalfPageDown => {
            if len > 0 {
                state.registry.repositories_cursor =
                    (state.registry.repositories_cursor + HALF_PAGE).min(len - 1);
            }
            true
        }
        Action::HalfPageUp => {
            state.registry.repositories_cursor =
                state.registry.repositories_cursor.saturating_sub(HALF_PAGE);
            true
        }
        Action::GotoTop => {
            state.registry.repositories_cursor = 0;
            true
        }
        Action::GotoBottom => {
            if len > 0 {
                state.registry.repositories_cursor = len - 1;
            }
            true
        }
        Action::StartSearch => {
            state.registry.repositories_filter.reset();
            state.registry.repositories_cursor = 0;
            state.registry.repositories_filter_active = true;
            true
        }
        Action::OpenSelected => {
            let repo = state
                .registry
                .filtered_repositories(&registry_id)
                .get(state.registry.repositories_cursor)
                .map(|r| r.name.clone());
            if let Some(name) = repo {
                state.registry.selected_repository = Some(name);
                state.registry.tags_cursor = 0;
                state.registry.tags_filter = tui_input::Input::default();
                state.view = View::RegistryTags;
            }
            true
        }
        Action::OpenLogs => {
            // `l` on a repository: the registry's access log pre-scoped to
            // that repository.
            let repo = state
                .registry
                .filtered_repositories(&registry_id)
                .get(state.registry.repositories_cursor)
                .map(|r| r.name.clone());
            if let Some(name) = repo {
                state
                    .registry
                    .enter_access_view(Some(name), View::RegistryRepositories);
                state.view = View::RegistryAccessLogs;
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::azure::registries::{Registry, Repository};
    use crate::azure::registry_logs::RepoActivity;
    use crate::config::Config;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn registry_fixture() -> Registry {
        Registry {
            id: "/subs/x/rg/y/cr/myreg".into(),
            name: "myreg".into(),
            resource_group: "rg".into(),
            subscription_id: "sub".into(),
            location: "westeurope".into(),
            sku: Some("Premium".into()),
            login_server: Some("myreg.azurecr.io".into()),
            admin_user_enabled: Some(false),
            public_network_access: Some("Enabled".into()),
            anonymous_pull_enabled: Some(false),
            created_at: None,
        }
    }

    fn fixture() -> AppState {
        let mut state = AppState::new(Config::default());
        state.view = View::RegistryRepositories;
        state.registry.selected_registry = Some(registry_fixture());
        state
    }

    fn repo(name: &str) -> Repository {
        Repository { name: name.into() }
    }

    #[test]
    fn renders_loading_when_pending() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state
            .registry
            .repositories_pending
            .insert("/subs/x/rg/y/cr/myreg".into());
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("loading repositories"));
    }

    #[test]
    fn renders_repositories() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state.registry.repositories.insert(
            "/subs/x/rg/y/cr/myreg".into(),
            vec![repo("alpine"), repo("team/svc")],
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("alpine"));
        assert!(buf.contains("team/svc"));
    }

    #[test]
    fn renders_activity_columns_with_zero_for_quiet_repo() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state.registry.repositories.insert(
            "/subs/x/rg/y/cr/myreg".into(),
            vec![repo("alpine"), repo("team/svc")],
        );
        let mut map = std::collections::HashMap::new();
        map.insert(
            "team/svc".to_string(),
            RepoActivity {
                pulls: 412,
                pushes: 2,
                last_pull: Some(chrono::Utc::now() - chrono::Duration::hours(3)),
            },
        );
        state
            .registry
            .repo_activity
            .insert("/subs/x/rg/y/cr/myreg".into(), map);
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("PULLS 7d"));
        assert!(buf.contains("412"));
        assert!(buf.contains("3h"));
        assert!(!buf.contains("no pulls/pushes logged"));
    }

    #[test]
    fn empty_activity_map_renders_dashes_and_note_not_zeros() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(140, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state
            .registry
            .repositories
            .insert("/subs/x/rg/y/cr/myreg".into(), vec![repo("alpine")]);
        state
            .registry
            .repo_activity
            .insert("/subs/x/rg/y/cr/myreg".into(), Default::default());
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("no pulls/pushes logged in 7d"));
        assert!(buf.contains("—"));
    }

    #[test]
    fn enter_pins_repository_and_drills_in() {
        let mut state = fixture();
        state
            .registry
            .repositories
            .insert("/subs/x/rg/y/cr/myreg".into(), vec![repo("alpine")]);
        assert!(handle(Action::OpenSelected, &mut state));
        assert_eq!(state.view, View::RegistryTags);
        assert_eq!(
            state.registry.selected_repository.as_deref(),
            Some("alpine")
        );
    }
}
