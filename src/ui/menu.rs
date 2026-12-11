//! The list of commands above the input line while a / command is typed.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use crate::app::App;
use crate::config::theme::Theme;

const MAX_ROWS: usize = 10;

pub fn height(app: &App, screen: usize) -> u16 {
    app.menu().len().min(MAX_ROWS).min(screen / 3) as u16
}

#[cfg(not(tarpaulin_include))]
pub fn draw(f: &mut Frame, app: &App, theme: &Theme, area: Rect) {
    let items = app.menu();
    let rows = area.height as usize;
    if items.is_empty() || rows == 0 {
        return;
    }
    let sel = app.menu_selected(items.len());
    let first = (sel + 1).saturating_sub(rows);
    let lines: Vec<Line> = items
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(i, m)| {
            let usage = format!("{} {}", m.name, m.args);
            let (pointer, color) = if i == sel {
                ("▸ ", theme.accent)
            } else {
                ("  ", theme.muted)
            };
            Line::styled(
                format!("{pointer}{usage:<24}  {}", m.help),
                Style::default().fg(color),
            )
        })
        .collect();
    f.render_widget(Paragraph::new(lines), area);
}
