//! Message content viewer for one Logic App run action / trigger firing: the
//! downloaded `inputs` and `outputs` payloads, pretty-printed (the backend
//! already formats JSON), in one pane driven by the shared
//! [`crate::ui::pager::Pager`].

#![allow(dead_code, unused_variables)]

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;

use crate::azure::logic_apps::ActionContent;
use crate::ui::events::Action;
use crate::ui::state::AppState;
use crate::ui::theme::Theme;

const FOOTER_EXTRA: &str = "  Esc back  r refresh  ? help";

pub fn render(frame: &mut Frame, area: Rect, state: &AppState, theme: &Theme) {
    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(area);

    let Some(source) = state.logic_apps.selected_content.as_ref() else {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.border))
            .title(" content ");
        let inner = block.inner(chunks[0]);
        frame.render_widget(block, chunks[0]);
        let p = Paragraph::new(Line::from(Span::styled(
            "no action selected.",
            Style::default().fg(theme.muted),
        )));
        frame.render_widget(p, inner);
        render_footer(frame, chunks[1], theme);
        return;
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border))
        .title(Line::from(Span::styled(
            format!(" content · {} ", source.title),
            Style::default().fg(theme.fg),
        )));
    let inner = block.inner(chunks[0]);
    frame.render_widget(block, chunks[0]);

    if let Some(err) = state.logic_apps.content_error.get(&source.key) {
        let p = Paragraph::new(ratatui::text::Text::styled(
            format!("error: {err}"),
            Style::default().fg(theme.critical),
        ))
        .wrap(Wrap { trim: false });
        frame.render_widget(p, inner);
        render_footer(frame, chunks[1], theme);
        return;
    }

    let loading = state.logic_apps.content_pending.contains(&source.key);
    match state.logic_apps.content.get(&source.key) {
        None if loading => {
            let p = Paragraph::new(Line::from(Span::styled(
                "downloading content …",
                Style::default().fg(theme.muted),
            )));
            frame.render_widget(p, inner);
        }
        None => {
            let p = Paragraph::new(Line::from(Span::styled(
                "press r to download content.",
                Style::default().fg(theme.muted),
            )));
            frame.render_widget(p, inner);
        }
        Some(content) => render_content(frame, inner, content, state, theme),
    }

    render_footer(frame, chunks[1], theme);
}

fn render_content(
    frame: &mut Frame,
    area: Rect,
    content: &ActionContent,
    state: &AppState,
    theme: &Theme,
) {
    let text = format_content_text(content);
    let lines: Vec<Line> = text
        .lines()
        .map(|l| {
            // Section separators get the accent color so inputs/outputs are
            // scannable while scrolling through a long payload.
            let style = if l.starts_with("── ") {
                Style::default().fg(theme.accent)
            } else {
                Style::default().fg(theme.fg)
            };
            Line::from(Span::styled(l.to_string(), style))
        })
        .collect();
    state
        .logic_apps
        .content_pager
        .render(frame, area, &lines, theme);
}

/// The pane text: an `inputs` section and an `outputs` section, each either
/// the (pretty-printed) payload or a placeholder for a side the source row
/// never had.
fn format_content_text(content: &ActionContent) -> String {
    let mut out = String::new();
    out.push_str("── inputs ──\n");
    out.push_str(content.inputs.as_deref().unwrap_or("(none)"));
    out.push_str("\n\n── outputs ──\n");
    out.push_str(content.outputs.as_deref().unwrap_or("(none)"));
    out
}

fn render_footer(frame: &mut Frame, area: Rect, theme: &Theme) {
    let p = Paragraph::new(Line::from(Span::styled(
        format!("{}{FOOTER_EXTRA}", crate::ui::pager::FOOTER_KEYS),
        Style::default().fg(theme.muted),
    )));
    frame.render_widget(p, area);
}

/// Full pane text for `y`, prefixed with the source title.
pub fn yank_text(state: &AppState) -> Option<String> {
    let source = state.logic_apps.selected_content.as_ref()?;
    let content = state.logic_apps.content.get(&source.key)?;
    Some(format!(
        "{}\n{}",
        source.title,
        format_content_text(content)
    ))
}

/// Movement, search, selection and yank all live in the shared pager (see
/// `AppState::active_pager`); the view has no keys of its own.
pub fn handle(action: Action, state: &mut AppState) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ui::state::{LogicContentSource, View};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn fixture() -> AppState {
        let mut state = AppState::new(Config::default());
        state.view = View::LogicAppContent;
        state.logic_apps.selected_content = Some(LogicContentSource {
            key: "wf/runs/r1/actions/Parse_JSON".into(),
            title: "Parse_JSON".into(),
            inputs: None,
            outputs: None,
            origin: View::LogicAppRunDetail,
        });
        state
    }

    #[test]
    fn renders_loading_state() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 10);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state
            .logic_apps
            .content_pending
            .insert("wf/runs/r1/actions/Parse_JSON".into());
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("downloading content"));
    }

    #[test]
    fn renders_sections_and_placeholders() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(120, 14);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        state.logic_apps.content.insert(
            "wf/runs/r1/actions/Parse_JSON".into(),
            ActionContent {
                inputs: Some("{\n  \"orderId\": 42\n}".into()),
                outputs: None,
            },
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(buf.contains("inputs"));
        assert!(buf.contains("orderId"));
        assert!(buf.contains("outputs"));
        assert!(buf.contains("(none)"));
    }

    #[test]
    fn goto_bottom_then_move_up_responds_immediately() {
        let theme = Theme::catppuccin_mocha();
        let backend = TestBackend::new(60, 8);
        let mut term = Terminal::new(backend).unwrap();
        let mut state = fixture();
        let long = (0..100)
            .map(|i| format!("\"line{i}\": {i}"))
            .collect::<Vec<_>>()
            .join(",\n");
        state.logic_apps.content.insert(
            "wf/runs/r1/actions/Parse_JSON".into(),
            ActionContent {
                inputs: Some(long),
                outputs: None,
            },
        );
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let pager = state.active_pager_mut().expect("content view has a pager");
        assert!(pager.handle(Action::GotoBottom).consumed);
        let last = pager.cursor();
        assert!(last > 90, "G must land on the last line, got {last}");
        assert!(pager.handle(Action::MoveUp).consumed);
        assert_eq!(pager.cursor(), last - 1);
        term.draw(|f| render(f, f.area(), &state, &theme)).unwrap();
        let buf = format!("{:?}", term.backend().buffer());
        assert!(
            buf.contains("(none)"),
            "the tail of the pane must be on screen"
        );
    }

    #[test]
    fn yank_includes_title_and_sections() {
        let mut state = fixture();
        state.logic_apps.content.insert(
            "wf/runs/r1/actions/Parse_JSON".into(),
            ActionContent {
                inputs: Some("{}".into()),
                outputs: Some("{\"ok\":true}".into()),
            },
        );
        let text = yank_text(&state).expect("yank text");
        assert!(text.starts_with("Parse_JSON\n"));
        assert!(text.contains("── inputs ──"));
        assert!(text.contains("{\"ok\":true}"));
    }
}
