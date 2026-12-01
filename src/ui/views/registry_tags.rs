//! Container Registry tags drill-in: lists tags for the pinned repository
//! inside the pinned registry. Terminal leaf in the registry chain.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Row, Table};
use ratatui::Frame;

use crate::ui::events::Action;
use crate::ui::state::{AppState, RegistryCache};
use crate::ui::theme::Theme;

const FOOTER_HINT: &str = "j/k move  / filter  Esc back  r refresh  y yank ref  ? help";

pub fn render(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(area);

    let filter_value = state.registry.tags_filter.value();
    let filter_active = state.registry.tags_filter_active;
    let registry = state.registry.selected_registry.as_ref();
    let repository = state.registry.selected_repository.as_deref();
    let key = registry
        .zip(repository)
        .map(|(r, repo)| RegistryCache::tags_key(&r.id, repo));
    let total = key
        .as_ref()
        .and_then(|k| state.registry.tags.get(k))
        .map(|v| v.len());
    let filtered = match (registry, repository) {
        (Some(r), Some(repo)) => state.registry.filtered_tags(&r.id, repo),
        _ => Vec::new(),
    };
    let count_label = match total {
        Some(t) if !filter_value.is_empty() => format!("· {} of {} ", filtered.len(), t),
        Some(t) => format!("· {t} "),
        None => String::new(),
    };
    let title_repo = repository.unwrap_or("?");
    let mut title_spans: Vec<Span> = vec![
        Span::styled(
            format!(" tags · {title_repo} "),
            Style::default().fg(theme.fg),
        ),
        Span::styled(count_label, Style::default().fg(theme.muted)),
    ];
    if filter_active || !filter_value.is_empty() {
        title_spans.push(Span::styled(
            format!("/{filter_value} "),
            Style::default().fg(theme.accent),
        ));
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
        super::filter_input_line(frame, sa, filter_value, theme);
    }

    let Some(key) = key else {
        super::muted_line(frame, body_area, "no repository selected.", theme);
        render_footer(frame, chunks[1], theme);
        return;
    };

    if let Some(err) = state.registry.tags_error.get(&key) {
        super::error_body(frame, body_area, err, theme);
        render_footer(frame, chunks[1], theme);
        return;
    }

    let tags = state.registry.tags.get(&key);
    let loading = state.registry.tags_pending.contains(&key);
    match tags {
        None if loading => {
            super::muted_line(frame, body_area, "loading tags …", theme);
        }
        None => {
            super::muted_line(frame, body_area, "press r to load tags.", theme);
        }
        Some(rows) if rows.is_empty() => {
            super::muted_line(
                frame,
                body_area,
                "no tags pushed for this repository.",
                theme,
            );
        }
        Some(_) if filtered.is_empty() => {
            super::muted_line(frame, body_area, "no tags match the current filter.", theme);
        }
        Some(_) => {
            let widths = [Constraint::Min(8)];
            let header_row = Row::new(vec!["TAG"]).style(
                Style::default()
                    .fg(theme.muted)
                    .add_modifier(Modifier::BOLD),
            );

            let body_rows: Vec<Row> = filtered
                .iter()
                .map(|t| {
                    Row::new(vec![
                        Cell::from(t.name.as_str()).style(Style::default().fg(theme.fg))
                    ])
                })
                .collect();

            let cursor = state.registry.tags_cursor.min(filtered.len() - 1);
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
                    view_top: &state.registry.tags_view_top,
                },
                state,
                theme,
            );
        }
    }

    render_footer(frame, chunks[1], theme);
}

fn render_footer(frame: &mut Frame, area: Rect, theme: &Theme) {
    super::muted_line(frame, area, FOOTER_HINT, theme);
}

/// Fully-qualified `{login_server}/{repo}:{tag}` for the currently-highlighted
/// tag. Returned by the global yank handler as the natural copy target — this
/// is the string a user is most likely to paste into a `docker pull`.
pub fn yank_text(state: &AppState) -> Option<String> {
    let registry = state.registry.selected_registry.as_ref()?;
    let repository = state.registry.selected_repository.as_deref()?;
    let tag = state
        .registry
        .filtered_tags(&registry.id, repository)
        .get(state.registry.tags_cursor)
        .map(|t| t.name.clone())?;
    Some(format!(
        "{}/{}:{}",
        registry.login_server_or_default(),
        repository,
        tag
    ))
}

pub fn handle(action: Action, state: &mut AppState) -> bool {
    let (Some(registry_id), Some(repository)) = (
        state
            .registry
            .selected_registry
            .as_ref()
            .map(|r| r.id.clone()),
        state.registry.selected_repository.clone(),
    ) else {
        return false;
    };
    let len = state
        .registry
        .filtered_tags(&registry_id, &repository)
        .len();

    if let Some(consumed) = super::filter_keys(
        action,
        &mut state.registry.tags_filter,
        &mut state.registry.tags_filter_active,
        &mut state.registry.tags_cursor,
    ) {
        return consumed;
    }

    match action {
        _ if super::move_cursor(action, &mut state.registry.tags_cursor, len) => true,
        Action::StartSearch => {
            state.registry.tags_filter.reset();
            state.registry.tags_cursor = 0;
            state.registry.tags_filter_active = true;
            true
        }
        // `Enter` is a leaf no-op for now: there's no detail view past tags.
        // We swallow it to prevent the global handler from doing something
        // surprising (e.g. closing a modal we don't own).
        Action::OpenSelected => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::azure::registries::{Registry, Tag};
    use crate::config::Config;
    use crate::ui::state::View;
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
        state.view = View::RegistryTags;
        state.registry.selected_registry = Some(registry_fixture());
        state.registry.selected_repository = Some("alpine".into());
        state
    }

    fn tag(name: &str) -> Tag {
        Tag { name: name.into() }
    }

    #[test]
    fn renders_tags() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(100, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state.registry.tags.insert(
            RegistryCache::tags_key("/subs/x/rg/y/cr/myreg", "alpine"),
            vec![tag("latest"), tag("3.18")],
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("latest"));
        assert!(buf.contains("3.18"));
        assert!(buf.contains("alpine"), "title should include the repo name");
    }

    #[test]
    fn yank_returns_docker_pull_ref() {
        let mut state = fixture();
        state.registry.tags.insert(
            RegistryCache::tags_key("/subs/x/rg/y/cr/myreg", "alpine"),
            vec![tag("latest")],
        );
        assert_eq!(
            yank_text(&state).as_deref(),
            Some("myreg.azurecr.io/alpine:latest"),
        );
    }

    #[test]
    fn renders_loading_state() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(100, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state
            .registry
            .tags_pending
            .insert(RegistryCache::tags_key("/subs/x/rg/y/cr/myreg", "alpine"));
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("loading tags"));
    }
}
