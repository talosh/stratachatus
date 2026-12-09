//! A permission prompt, above the input line.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::app::App;
use crate::config::theme::Theme;

/// The whole command: it must be possible to read what one allows.
fn command<'a>(app: &'a App, theme: &Theme) -> Option<Paragraph<'a>> {
    let perm = app.pending_permission.as_ref()?;
    let mut rows = perm.command.split('\n');
    let mut lines = vec![Line::from(vec![
        Span::styled(
            format!("⚙ {} ", perm.tool_name),
            Style::default().fg(theme.tool_name),
        ),
        Span::styled(rows.next().unwrap_or(""), Style::default().fg(theme.fg)),
    ])];
    lines.extend(rows.map(|r| Line::styled(r, Style::default().fg(theme.fg))));
    Some(Paragraph::new(lines).wrap(Wrap { trim: false }))
}

/// Rows needed, at most `max`; 0 without a prompt.
pub fn height(app: &App, theme: &Theme, width: u16, max: usize) -> u16 {
    command(app, theme).map_or(0, |p| (p.line_count(width) + 1).min(max.max(2)) as u16)
}

#[cfg(not(tarpaulin_include))]
pub fn draw(f: &mut Frame, app: &App, theme: &Theme, area: Rect) {
    let Some(text) = command(app, theme) else {
        return;
    };
    if area.height == 0 {
        return;
    }
    let shown = area.height - 1;
    let hidden = text.line_count(area.width).saturating_sub(shown as usize);
    let top = Rect {
        height: shown,
        ..area
    };
    let bottom = Rect {
        y: area.y + shown,
        height: 1,
        ..area
    };
    f.render_widget(text, top);

    let key = |s: &'static str, color| {
        Span::styled(s, Style::default().fg(color).add_modifier(Modifier::BOLD))
    };
    let plain = |s: &'static str| Span::styled(s, Style::default().fg(theme.fg));
    let mut hint = Vec::new();
    if hidden > 0 {
        let more = format!("(+{hidden} lines) ");
        hint.push(Span::styled(more, Style::default().fg(theme.tool_denied)));
    }
    hint.push(key("Enter", theme.accent));
    hint.push(plain(if app.input_buffer.is_empty() {
        " always allow  "
    } else {
        " (on an empty line) always allow  "
    }));
    hint.extend([
        key("/allow", theme.tool_ok),
        plain(" once  "),
        key("/deny", theme.tool_denied),
        plain("  "),
        key("/", theme.accent),
        plain(" more"),
    ]);
    f.render_widget(Paragraph::new(Line::from(hint)), bottom);
}
