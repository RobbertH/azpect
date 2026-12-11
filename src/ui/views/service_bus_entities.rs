//! Service Bus entities drill-in: queues *or* topics inside the pinned
//! namespace in [`crate::ui::state::ServiceBusCache::selected_namespace`].
//! Tab / Shift-Tab toggles between the two kinds (mirroring the Key Vault
//! secrets/certs toggle). The active / dead-letter message counts are the
//! point of this view — a non-zero dead-letter depth is flagged in colour.
//!
//! Enter on a topic pins it and opens [`View::ServiceBusSubscriptions`]; queues
//! are terminal (Enter is a no-op there).

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Cell, Row};
use ratatui::Frame;

use super::{name_col_width, truncate_ellipsis};
use crate::azure::service_bus::{EntityKind, ServiceBusQueue, ServiceBusTopic};
use crate::ui::events::Action;
use crate::ui::list_nav::{ListAt, OWN_ID};
use crate::ui::state::{AppState, View};
use crate::ui::theme::Theme;

const FOOTER_HINT: &str =
    "j/k move  Tab queues/topics  Enter subs (topics)  f fav  F favs-only  / filter  Esc back  r refresh  y yank  o portal  ? help";

pub fn render(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(area);

    let kind = state.service_bus.entity_kind;
    let kind_label = kind.label();
    let nav = &state.service_bus.entities_nav;

    let (total, filtered_len) = match (state.service_bus.selected_namespace.as_ref(), kind) {
        (Some(ns), EntityKind::Queue) => (
            state.service_bus.queues.get(&ns.id).map(|v| v.len()),
            state
                .service_bus
                .filtered_queues(&ns.id, &state.config)
                .len(),
        ),
        (Some(ns), EntityKind::Topic) => (
            state.service_bus.topics.get(&ns.id).map(|v| v.len()),
            state
                .service_bus
                .filtered_topics(&ns.id, &state.config)
                .len(),
        ),
        (None, _) => (None, 0),
    };
    let count_label = nav.count_label(total, filtered_len);
    let mut title_spans: Vec<Span> = vec![
        Span::styled(format!(" {kind_label} "), Style::default().fg(theme.fg)),
        Span::styled(count_label, Style::default().fg(theme.muted)),
        Span::styled("[Tab: switch]", Style::default().fg(theme.muted)),
        Span::raw(" "),
    ];
    nav.push_chips(&mut title_spans, theme);
    let inner = super::titled_block(frame, chunks[0], title_spans, theme);

    let body_area = nav.filter_box(frame, inner, theme);

    let Some(ns) = state.service_bus.selected_namespace.as_ref() else {
        super::muted_line(frame, body_area, "no namespace selected.", theme);
        super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
        return;
    };

    let (error, pending, has_rows) = match kind {
        EntityKind::Queue => (
            state.service_bus.queues_error.get(&ns.id),
            state.service_bus.queues_pending.contains(&ns.id),
            state.service_bus.queues.contains_key(&ns.id),
        ),
        EntityKind::Topic => (
            state.service_bus.topics_error.get(&ns.id),
            state.service_bus.topics_pending.contains(&ns.id),
            state.service_bus.topics.contains_key(&ns.id),
        ),
    };

    if let Some(err) = error {
        super::error_body(frame, body_area, err, theme);
        super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
        return;
    }

    if !has_rows {
        let msg = if pending {
            format!("loading {kind_label} …")
        } else {
            format!("press r to load {kind_label}.")
        };
        super::muted_line(frame, body_area, msg, theme);
        super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
        return;
    }

    match kind {
        EntityKind::Queue => render_queues(frame, body_area, state, &ns.id, theme),
        EntityKind::Topic => render_topics(frame, body_area, state, &ns.id, theme),
    }

    super::muted_line(frame, chunks[1], FOOTER_HINT, theme);
}

fn render_queues(frame: &mut Frame, area: Rect, state: &AppState, ns_id: &str, theme: &Theme) {
    let nav = &state.service_bus.entities_nav;
    let filtered = state.service_bus.filtered_queues(ns_id, &state.config);
    if filtered.is_empty() {
        let msg = if nav.is_narrowed() {
            nav.empty_note("queues")
        } else {
            "no queues in this namespace.".to_string()
        };
        super::muted_line(frame, area, msg, theme);
        return;
    }

    // NAME absorbs the leftover width; on a narrow terminal it caps to the
    // budget and truncates with an ellipsis (see `queue_row`) rather than
    // pushing the ACTIVE/DLQ counts — the point of this view — off-screen.
    // `fixed_w` sums the Length()s below; keep the two in sync.
    let fixed_w: u16 = 10 + 8 + 8 + 8 + 8 + 7;
    let longest = filtered
        .iter()
        .map(|q| q.name.chars().count() as u16)
        .max()
        .unwrap_or(0);
    let name_w = name_col_width(area.width, fixed_w, 7, longest);

    let widths = [
        Constraint::Length(name_w), // NAME
        Constraint::Length(10),     // STATUS
        Constraint::Length(8),      // ACTIVE
        Constraint::Length(8),      // DLQ
        Constraint::Length(8),      // SCHED
        Constraint::Length(8),      // TOTAL
        Constraint::Length(7),      // MAXDEL
    ];
    let header_row = Row::new(vec![
        "NAME", "STATUS", "ACTIVE", "DLQ", "SCHED", "TOTAL", "MAXDEL",
    ])
    .style(theme.table_header());

    let body_rows: Vec<Row> = filtered
        .iter()
        .map(|q| queue_row(q, name_w, theme))
        .collect();

    // Offset persisted across frames so the window only scrolls when the
    // cursor pushes against an edge (ratatui reconciles it during render).
    crate::ui::rows::render_list(
        frame,
        area,
        header_row,
        body_rows,
        widths,
        nav.rows(&filtered, OWN_ID, &state.config),
        state,
        theme,
    );
}

fn queue_row<'a>(q: &'a ServiceBusQueue, name_w: u16, theme: &Theme) -> Row<'a> {
    Row::new(vec![
        Cell::from(truncate_ellipsis(&q.name, name_w as usize))
            .style(Style::default().fg(theme.fg)),
        status_cell(q.status.as_deref(), theme),
        Cell::from(q.counts.active.to_string()).style(Style::default().fg(theme.fg)),
        dlq_cell(q.counts.dead_letter, theme),
        Cell::from(q.counts.scheduled.to_string()).style(Style::default().fg(theme.muted)),
        Cell::from(opt_num(q.total_message_count)).style(Style::default().fg(theme.muted)),
        Cell::from(opt_num(q.max_delivery_count)).style(Style::default().fg(theme.muted)),
    ])
}

fn render_topics(frame: &mut Frame, area: Rect, state: &AppState, ns_id: &str, theme: &Theme) {
    let nav = &state.service_bus.entities_nav;
    let filtered = state.service_bus.filtered_topics(ns_id, &state.config);
    if filtered.is_empty() {
        let msg = if nav.is_narrowed() {
            nav.empty_note("topics")
        } else {
            "no topics in this namespace.".to_string()
        };
        super::muted_line(frame, area, msg, theme);
        return;
    }

    // Same budget-capped NAME treatment as `render_queues` (see the comment
    // there); topic names share the same generous Service Bus length limit.
    let fixed_w: u16 = 10 + 6 + 12;
    let longest = filtered
        .iter()
        .map(|t| t.name.chars().count() as u16)
        .max()
        .unwrap_or(0);
    let name_w = name_col_width(area.width, fixed_w, 4, longest);

    let widths = [
        Constraint::Length(name_w), // NAME
        Constraint::Length(10),     // STATUS
        Constraint::Length(6),      // SUBS
        Constraint::Length(12),     // SIZE
    ];
    let header_row = Row::new(vec!["NAME", "STATUS", "SUBS", "SIZE"]).style(theme.table_header());

    let body_rows: Vec<Row> = filtered
        .iter()
        .map(|t| topic_row(t, name_w, theme))
        .collect();

    // Offset persisted across frames so the window only scrolls when the
    // cursor pushes against an edge (ratatui reconciles it during render).
    crate::ui::rows::render_list(
        frame,
        area,
        header_row,
        body_rows,
        widths,
        nav.rows(&filtered, OWN_ID, &state.config),
        state,
        theme,
    );
}

fn topic_row<'a>(t: &'a ServiceBusTopic, name_w: u16, theme: &Theme) -> Row<'a> {
    Row::new(vec![
        Cell::from(truncate_ellipsis(&t.name, name_w as usize))
            .style(Style::default().fg(theme.fg)),
        status_cell(t.status.as_deref(), theme),
        Cell::from(opt_num(t.subscription_count)).style(Style::default().fg(theme.fg)),
        Cell::from(format_bytes(t.size_bytes)).style(Style::default().fg(theme.muted)),
    ])
}

/// Dead-letter cell: zero is muted, any positive depth is flagged so a backed-up
/// dead-letter queue jumps out while scanning the list.
fn dlq_cell<'a>(count: i64, theme: &Theme) -> Cell<'a> {
    if count > 0 {
        Cell::from(count.to_string()).style(
            Style::default()
                .fg(theme.critical)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Cell::from("0").style(Style::default().fg(theme.muted))
    }
}

fn status_cell<'a>(status: Option<&str>, theme: &Theme) -> Cell<'a> {
    match status {
        Some("Active") => Cell::from("Active").style(Style::default().fg(theme.healthy)),
        Some(s) => Cell::from(s.to_string()).style(Style::default().fg(theme.degraded)),
        None => Cell::from("?").style(Style::default().fg(theme.muted)),
    }
}

fn opt_num(v: Option<i64>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "—".to_string(),
    }
}

/// Human-readable byte size (B / KiB / MiB / GiB). `None` → "—".
fn format_bytes(bytes: Option<i64>) -> String {
    let Some(b) = bytes else {
        return "—".to_string();
    };
    if b < 1024 {
        return format!("{b} B");
    }
    let units = ["KiB", "MiB", "GiB", "TiB"];
    let mut value = b as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", units[unit])
}

/// Bare name of the entity (queue or topic) currently under the cursor. The
/// global yank handler prepends the namespace name.
pub fn yank_text(state: &AppState) -> Option<String> {
    let ns = state.service_bus.selected_namespace.as_ref()?;
    match state.service_bus.entity_kind {
        EntityKind::Queue => state
            .service_bus
            .filtered_queues(&ns.id, &state.config)
            .get(state.service_bus.entities_nav.cursor)
            .map(|q| q.name.clone()),
        EntityKind::Topic => state
            .service_bus
            .filtered_topics(&ns.id, &state.config)
            .get(state.service_bus.entities_nav.cursor)
            .map(|t| t.name.clone()),
    }
}

/// Toggle between queues and topics, resetting the shared cursor + filter so
/// the user lands at the top of the other list cleanly.
fn toggle_kind(state: &mut AppState) {
    state.service_bus.entity_kind = match state.service_bus.entity_kind {
        EntityKind::Queue => EntityKind::Topic,
        EntityKind::Topic => EntityKind::Queue,
    };
    state.service_bus.entities_nav.reset();
}

/// What a key press acts on in whichever of the two lists is on screen.
fn list_at(state: &AppState) -> Option<ListAt> {
    let sb = &state.service_bus;
    let ns_id = &sb.selected_namespace.as_ref()?.id;
    let nav = &sb.entities_nav;
    Some(match sb.entity_kind {
        EntityKind::Queue => nav.at(&sb.filtered_queues(ns_id, &state.config), OWN_ID),
        EntityKind::Topic => nav.at(&sb.filtered_topics(ns_id, &state.config), OWN_ID),
    })
}

pub fn handle(action: Action, state: &mut AppState) -> bool {
    let Some(at) = list_at(state) else {
        return false;
    };
    if let Some(consumed) = state
        .service_bus
        .entities_nav
        .handle(action, at, &mut state.config)
    {
        return consumed;
    }

    match action {
        Action::NextPanel | Action::PrevPanel => {
            toggle_kind(state);
            true
        }
        Action::OpenSelected => {
            // Topics drill into their subscriptions; queues are terminal.
            if state.service_bus.entity_kind == EntityKind::Topic {
                let ns_id = state
                    .service_bus
                    .selected_namespace
                    .as_ref()
                    .map(|n| n.id.clone());
                let topic = ns_id.and_then(|id| {
                    state
                        .service_bus
                        .filtered_topics(&id, &state.config)
                        .get(state.service_bus.entities_nav.cursor)
                        .map(|t| t.name.clone())
                });
                if let Some(topic) = topic {
                    state.service_bus.selected_topic = Some(topic);
                    state.service_bus.subscriptions_nav.reset();
                    state.view = View::ServiceBusSubscriptions;
                }
            }
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::azure::service_bus::{CountDetails, ServiceBusNamespace, ServiceBusTopic};
    use crate::config::Config;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn namespace() -> ServiceBusNamespace {
        ServiceBusNamespace {
            id: "/subs/s/rg/r/providers/Microsoft.ServiceBus/namespaces/ns".into(),
            name: "ns".into(),
            resource_group: "rg".into(),
            subscription_id: "s".into(),
            location: "westeurope".into(),
            sku: Some("Standard".into()),
            status: Some("Active".into()),
            endpoint: None,
            created_at: None,
        }
    }

    fn fixture() -> AppState {
        let mut state = AppState::new(Config::default());
        state.view = View::ServiceBusEntities;
        state.service_bus.selected_namespace = Some(namespace());
        state
    }

    fn queue(name: &str, active: i64, dead_letter: i64) -> ServiceBusQueue {
        ServiceBusQueue {
            id: format!("/subs/s/rg/r/providers/Microsoft.ServiceBus/namespaces/ns/queues/{name}"),
            name: name.into(),
            status: Some("Active".into()),
            total_message_count: Some(active + dead_letter),
            counts: CountDetails {
                active,
                dead_letter,
                ..Default::default()
            },
            max_delivery_count: Some(10),
            size_bytes: Some(2048),
            requires_session: Some(false),
            updated_at: None,
        }
    }

    fn topic(name: &str, subs: i64) -> ServiceBusTopic {
        ServiceBusTopic {
            id: format!("/subs/s/rg/r/providers/Microsoft.ServiceBus/namespaces/ns/topics/{name}"),
            name: name.into(),
            status: Some("Active".into()),
            subscription_count: Some(subs),
            size_bytes: Some(1024),
            updated_at: None,
        }
    }

    #[test]
    fn renders_queue_counts() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state
            .service_bus
            .queues
            .insert(namespace().id, vec![queue("orders", 40, 3)]);
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("orders"), "queue name should render");
        assert!(buf.contains("ACTIVE"), "active header should render");
        assert!(buf.contains("DLQ"), "dlq header should render");
    }

    #[test]
    fn tab_toggles_kind_and_resets_cursor() {
        let mut state = fixture();
        state.service_bus.entities_nav.cursor = 4;
        assert_eq!(state.service_bus.entity_kind, EntityKind::Queue);
        assert!(handle(Action::NextPanel, &mut state));
        assert_eq!(state.service_bus.entity_kind, EntityKind::Topic);
        assert_eq!(state.service_bus.entities_nav.cursor, 0);
        assert!(handle(Action::PrevPanel, &mut state));
        assert_eq!(state.service_bus.entity_kind, EntityKind::Queue);
    }

    #[test]
    fn enter_on_topic_drills_into_subscriptions() {
        let mut state = fixture();
        state.service_bus.entity_kind = EntityKind::Topic;
        state
            .service_bus
            .topics
            .insert(namespace().id, vec![topic("events", 2)]);
        assert!(handle(Action::OpenSelected, &mut state));
        assert_eq!(state.view, View::ServiceBusSubscriptions);
        assert_eq!(state.service_bus.selected_topic.as_deref(), Some("events"));
    }

    #[test]
    fn enter_on_queue_is_terminal() {
        let mut state = fixture();
        state.service_bus.entity_kind = EntityKind::Queue;
        state
            .service_bus
            .queues
            .insert(namespace().id, vec![queue("orders", 1, 0)]);
        assert!(handle(Action::OpenSelected, &mut state));
        // Stays put — queues have no deeper level.
        assert_eq!(state.view, View::ServiceBusEntities);
        assert!(state.service_bus.selected_topic.is_none());
    }

    #[test]
    fn yank_returns_selected_entity_name() {
        let mut state = fixture();
        state.service_bus.queues.insert(
            namespace().id,
            vec![queue("first", 0, 0), queue("second", 0, 0)],
        );
        state.service_bus.entities_nav.cursor = 1;
        assert_eq!(yank_text(&state).as_deref(), Some("second"));
    }

    #[test]
    fn format_bytes_scales_units() {
        assert_eq!(format_bytes(None), "—");
        assert_eq!(format_bytes(Some(512)), "512 B");
        assert_eq!(format_bytes(Some(2048)), "2.0 KiB");
        assert_eq!(format_bytes(Some(5 * 1024 * 1024)), "5.0 MiB");
    }
}
