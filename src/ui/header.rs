use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};

use crate::app::App;
use crate::config::theme::Theme;

#[cfg(not(tarpaulin_include))]
pub fn draw(f: &mut Frame, app: &App, theme: &Theme, area: Rect) {
    let version = env!("CARGO_PKG_VERSION");

    // Health indicator
    let (health_dot, health_label, health_color) = match app.server_healthy {
        Some(true) => ("●", "Online", theme.tool_ok),
        Some(false) => ("●", "Offline", theme.tool_denied),
        None => ("●", "Checking", theme.thinking_header),
    };

    // Memory indicator
    let mem_label = if app.memory.is_some() {
        " [mem]"
    } else if app.memory_disabled_reason.is_some() {
        " [mem:off]"
    } else {
        ""
    };

    // Background tasks indicator
    let bg_count = app.bg_tasks.active_count();

    // Line 1: model, server, health, memory
    let mut line1_spans = vec![
        Span::styled("Model: ", Style::default().fg(theme.muted)),
        Span::styled(&app.active_model, Style::default().fg(theme.tool_ok)),
        Span::styled("  Server: ", Style::default().fg(theme.muted)),
        Span::styled(&app.active_server_name, Style::default().fg(theme.fg)),
        Span::styled("  Status: ", Style::default().fg(theme.muted)),
        Span::styled(
            format!("{health_dot} {health_label}"),
            Style::default().fg(health_color),
        ),
    ];

    if !mem_label.is_empty() {
        line1_spans.push(Span::styled(mem_label, Style::default().fg(theme.tool_ok)));
    }

    if bg_count > 0 {
        line1_spans.push(Span::styled(
            format!("  \u{2699} {} bg", bg_count),
            Style::default().fg(theme.accent),
        ));
    }

    // Thinking level (Claude Code style indicator); hidden at the default.
    let level = app.effective_thinking();
    if level != crate::thinking::Level::Default || app.thinking_budget.is_some() {
        let mut label = format!("  \u{2234} think {}", level.name());
        if app.turn_ultrathink {
            label.push_str(" (ultrathink)");
        }
        if let Some(b) = app.thinking_budget {
            label.push_str(&format!(
                " \u{2264}{}",
                crate::api::context::short(b.into())
            ));
        }
        line1_spans.push(Span::styled(
            label,
            Style::default().fg(theme.thinking_header),
        ));
    }

    let line1 = Line::from(line1_spans);

    // Line 2: context window usage + last turn
    let line2 = context_line(app, theme);

    let block = Block::default()
        .title(format!("llama-chat v{version}"))
        .title_style(
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme.border));

    let header = Paragraph::new(vec![line1, line2])
        .block(block)
        .style(Style::default().bg(theme.bg));

    f.render_widget(header, area);
}

/// "Context: 12.3k / 262k (4.7%) · last 11.9k in (11.2k cached) / 412 out".
/// The percentage turns accent at 70% and red at 90%.
fn context_line<'a>(app: &App, theme: &Theme) -> Line<'a> {
    use crate::api::context::short;
    let muted = Style::default().fg(theme.muted);
    let Some((used, est)) = app.context_used else {
        let label = match app.context_limit {
            Some((n, _)) => format!("Context: — / {}", short(n)),
            None => "Context: \u{2014}".to_string(),
        };
        return Line::from(Span::styled(label, muted.add_modifier(Modifier::ITALIC)));
    };
    let approx = if est { "≈" } else { "" };
    let mut spans = vec![
        Span::styled("Context: ", muted),
        Span::styled(
            format!("{approx}{}", short(used)),
            Style::default().fg(theme.fg),
        ),
    ];
    if let Some((limit, _)) = app.context_limit {
        let pct = used as f64 * 100.0 / limit as f64;
        let color = if pct >= 90.0 {
            theme.tool_denied
        } else if pct >= 70.0 {
            theme.accent
        } else {
            theme.fg
        };
        spans.push(Span::styled(format!(" / {} ", short(limit)), muted));
        spans.push(Span::styled(
            format!("({pct:.1}%)"),
            Style::default().fg(color),
        ));
    }
    if let Some(ref u) = app.last_token_usage {
        let cached = u
            .cached_tokens()
            .filter(|&c| c > 0)
            .map(|c| format!(" ({} cached)", short(c.into())))
            .unwrap_or_default();
        spans.push(Span::styled(
            format!(
                " · last {}{} in{cached} / {} out",
                approx,
                short(u.prompt_tokens.into()),
                short(u.completion_tokens.into())
            ),
            muted,
        ));
    }
    Line::from(spans)
}
