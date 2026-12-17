pub mod chat;
pub mod header;
pub mod input;
pub mod menu;
pub mod prompt;
pub mod terminal_colors;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::style::Style;

use crate::app::App;
use crate::config::theme::Theme;

/// The theme color for a tint chosen outside the UI.
fn tint(theme: &Theme, tint: crate::app::Tint) -> ratatui::style::Color {
    use crate::app::Tint;
    match tint {
        Tint::Fg => theme.fg,
        Tint::Muted => theme.muted,
        Tint::Accent => theme.accent,
        Tint::Ok => theme.tool_ok,
        Tint::Denied => theme.tool_denied,
        Tint::Tool => theme.tool_name,
        Tint::User => theme.user_text,
        Tint::Thinking => theme.thinking_header,
        Tint::Border => theme.border,
        Tint::Queued => theme.queued,
    }
}

fn wrap_indent(indent: usize, width: usize) -> usize {
    // Leave room for text, including double-width characters.
    indent.min(width / 2).min(width.saturating_sub(2))
}

#[cfg(not(tarpaulin_include))]
pub fn draw(f: &mut Frame, app: &App, theme: &Theme) {
    let main = f.area();
    f.buffer_mut()
        .set_style(main, Style::default().fg(theme.fg).bg(theme.bg));
    let rows = main.height as usize;
    // At most half the screen; taller input scrolls inside the box.
    let input_height = input::height(app, main.width as usize, (rows / 2).max(1));
    let prompt_height = prompt::height(app, theme, main.width, rows / 2);
    let menu_height = menu::height(app, rows);

    // header | chat | prompt | menu | input and footer
    let v_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header::HEIGHT),
            Constraint::Min(1),
            Constraint::Length(prompt_height),
            Constraint::Length(menu_height),
            Constraint::Length(input_height),
        ])
        .split(main);

    header::draw(f, app, theme, v_chunks[0]);
    chat::draw(f, app, theme, v_chunks[1]);
    prompt::draw(f, app, theme, v_chunks[2]);
    menu::draw(f, app, theme, v_chunks[3]);
    input::draw(f, app, theme, v_chunks[4]);
    blank_control_characters(f.buffer_mut());
}

/// `Paragraph` puts control characters into cells as they are, and the backend
/// prints them: one SO from a tool's output leaves the whole terminal in the
/// line-drawing charset, and an ESC can do worse.
fn blank_control_characters(buffer: &mut ratatui::buffer::Buffer) {
    for cell in &mut buffer.content {
        if cell.symbol().contains(char::is_control) {
            cell.set_symbol(" ");
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::{Terminal, backend::TestBackend, style::Color};

    use super::*;
    use crate::app::{ChatEntry, TodoItem};
    use crate::config::theme::ColorDepth;

    #[test]
    fn control_characters_in_output_never_reach_the_terminal() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Default::default(), Default::default(), tx, None).unwrap();
        // SO and ESC ( 0 both switch a terminal to the line-drawing charset.
        app.messages.push(ChatEntry::ToolCall {
            name: "shell".into(),
            command: "echo \x0e a \x1b(0 b \u{9b}2J".into(),
            status: "allowed".into(),
        });
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|f| draw(f, &app, &Theme::dark())).unwrap();
        for cell in terminal.backend().buffer().content() {
            assert!(
                !cell.symbol().contains(char::is_control),
                "{:?}",
                cell.symbol()
            );
        }
    }

    #[test]
    fn terminal_canvas_and_status_text_inherit_the_profile_colors() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Default::default(), Default::default(), tx, None).unwrap();
        app.server_healthy = Some(true);
        app.todo_items.push(TodoItem {
            text: "Check colors".into(),
            done: true,
        });
        app.messages.push(ChatEntry::ToolCall {
            name: "shell".into(),
            command: "echo hello".into(),
            status: "allowed".into(),
        });
        let theme = Theme::for_terminal(
            "light",
            &Default::default(),
            ColorDepth::Indexed,
            Some((255, 255, 255)),
            None,
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 13)).unwrap();
        terminal.draw(|f| draw(f, &app, &theme)).unwrap();
        let buffer = terminal.backend().buffer();
        assert!(buffer.content().iter().all(|cell| cell.bg == Color::Reset));

        for (text, expected) in [
            ("●", theme.tool_ok),
            ("✓", theme.muted),
            ("Online", Color::Reset),
            ("allowed", Color::Reset),
            ("Tasks 1/1 done", Color::Reset),
            ("echo hello", Color::Reset),
        ] {
            let cells = buffer
                .content()
                .windows(text.chars().count())
                .find(|cells| cells.iter().map(|cell| cell.symbol()).collect::<String>() == text)
                .unwrap_or_else(|| panic!("{text} missing from terminal"));
            assert!(cells.iter().all(|cell| cell.fg == expected), "{text}");
        }
    }
}
