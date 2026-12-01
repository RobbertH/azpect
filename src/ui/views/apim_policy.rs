//! APIM operation policy panel. Reached from [`super::apim_operations`] via
//! Enter. Renders the operation's policy XML in a scrollable paragraph; vim
//! keys move the cursor, `g`/`G` jump to top/bottom.

#![allow(dead_code, unused_variables)]

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;

use crate::ui::events::Action;
use crate::ui::state::AppState;
use crate::ui::theme::Theme;

const FOOTER_EXTRA: &str = "  o portal  Esc back  r refresh  ? help";

pub fn render(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .split(area);

    let op_id = state.apim.selected_operation_id.as_deref();
    let header_label = op_id
        .and_then(short_operation_label)
        .unwrap_or_else(|| "(no operation)".to_string());

    let header = Paragraph::new(Line::from(vec![
        Span::styled(
            " policy ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            header_label,
            Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
        ),
    ]));
    frame.render_widget(header, chunks[0]);

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border))
        .title(Span::styled(" xml ", Style::default().fg(theme.fg)));
    let inner = block.inner(chunks[1]);
    frame.render_widget(block, chunks[1]);

    let Some(op_id) = op_id else {
        let p = Paragraph::new(Line::from(Span::styled(
            "no operation selected.",
            Style::default().fg(theme.muted),
        )));
        frame.render_widget(p, inner);
        render_footer(frame, chunks[2], theme);
        return;
    };

    if let Some(err) = state.apim.policy_error.get(op_id) {
        // `Text` keeps any line breaks from a pretty-printed JSON error body;
        // `wrap` folds long lines so nothing runs off the right edge.
        let p = Paragraph::new(Text::styled(
            format!("error: {err}"),
            Style::default().fg(theme.critical),
        ))
        .wrap(Wrap { trim: false });
        frame.render_widget(p, inner);
        render_footer(frame, chunks[2], theme);
        return;
    }

    let loading = state.apim.policy_pending.contains(op_id);
    match state.apim.policy.get(op_id) {
        None if loading => {
            let p = Paragraph::new(Line::from(Span::styled(
                "loading policy …",
                Style::default().fg(theme.muted),
            )));
            frame.render_widget(p, inner);
        }
        None => {
            let p = Paragraph::new(Line::from(Span::styled(
                "press r to load policy.",
                Style::default().fg(theme.muted),
            )));
            frame.render_widget(p, inner);
        }
        Some(None) => {
            let p = Paragraph::new(Line::from(Span::styled(
                "no policy configured for this operation.",
                Style::default().fg(theme.muted),
            )));
            frame.render_widget(p, inner);
        }
        Some(Some(xml)) => {
            let lines: Vec<Line> = xml
                .lines()
                .map(|l| Line::from(Span::styled(l.to_string(), Style::default().fg(theme.fg))))
                .collect();
            state.apim.policy_pager.render(frame, inner, &lines, theme);
        }
    }

    render_footer(frame, chunks[2], theme);
}

fn render_footer(frame: &mut Frame, area: Rect, theme: &Theme) {
    let p = Paragraph::new(Line::from(Span::styled(
        format!("{}{FOOTER_EXTRA}", crate::ui::pager::FOOTER_KEYS),
        Style::default().fg(theme.muted),
    )));
    frame.render_widget(p, area);
}

/// Pull the last two segments off a `…/apis/{api}/operations/{op}` id so the
/// header reads `{api}/{op}` instead of the full ARM path.
fn short_operation_label(op_id: &str) -> Option<String> {
    let trimmed = op_id.trim_end_matches('/');
    let parts: Vec<&str> = trimmed.split('/').collect();
    let mut rev = parts.iter().rev();
    let op = rev.next()?;
    // skip "operations"
    rev.next()?;
    let api = rev.next()?;
    Some(format!("{api}/{op}"))
}

/// Movement, search, selection and yank all live in the shared pager (see
/// `AppState::active_pager`); the view has no keys of its own.
pub fn handle(action: Action, state: &mut AppState) -> bool {
    false
}

/// Selected operation's raw policy XML, for yank purposes. `None` when no
/// policy is loaded or APIM reported the operation has no policy configured.
pub fn yank_text(state: &AppState) -> Option<String> {
    let id = state.apim.selected_operation_id.as_deref()?;
    state.apim.policy.get(id)?.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ui::state::View;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn fixture() -> AppState {
        let mut state = AppState::new(Config::default());
        state.view = View::ApimPolicy;
        state.apim.selected_operation_id =
            Some("/svc/myapim/apis/echo/operations/get-resource".into());
        state
    }

    #[test]
    fn short_label_extracts_api_and_op() {
        assert_eq!(
            short_operation_label("/svc/myapim/apis/echo/operations/get-resource"),
            Some("echo/get-resource".to_string())
        );
        assert!(short_operation_label("not-an-arm-id").is_none());
    }

    #[test]
    fn renders_policy_text() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(80, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state.apim.policy.insert(
            state.apim.selected_operation_id.clone().unwrap(),
            Some("<policies><inbound>hello</inbound></policies>".to_string()),
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("policies"));
    }

    #[test]
    fn renders_no_policy_placeholder() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(80, 12);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state
            .apim
            .policy
            .insert(state.apim.selected_operation_id.clone().unwrap(), None);
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("no policy configured"));
    }

    #[test]
    fn pager_drives_movement_and_search() {
        let theme = Theme::catppuccin_mocha();
        let mut term = Terminal::new(TestBackend::new(60, 12)).unwrap();
        let mut state = fixture();
        state.apim.policy.insert(
            state.apim.selected_operation_id.clone().unwrap(),
            Some("a\nb\nc".to_string()),
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        // The view itself has no keys; the registered pager owns them.
        assert!(!handle(Action::MoveDown, &mut state));
        let pager = state.active_pager_mut().expect("policy view has a pager");
        assert!(pager.handle(Action::GotoBottom).consumed);
        assert_eq!(pager.cursor(), 2);
        assert!(pager.handle(Action::MoveDown).consumed);
        assert_eq!(pager.cursor(), 2, "clamped");
        assert!(pager.handle(Action::GotoTop).consumed);
        assert_eq!(pager.cursor(), 0);
        assert!(pager.handle(Action::StartSearch).consumed);
    }
}
