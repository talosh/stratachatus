pub mod chat;
pub mod header;
pub mod input;
pub mod menu;
pub mod prompt;
pub mod tasks;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};

use crate::app::App;
use crate::config::theme::Theme;

#[cfg(not(tarpaulin_include))]
pub fn draw(f: &mut Frame, app: &App, theme: &Theme) {
    let main = f.area();
    let rows = main.height as usize;
    // At most half the screen; taller input scrolls inside the box.
    let input_height = input::height(app, main.width as usize, (rows / 2).max(1));
    let prompt_height = prompt::height(app, theme, main.width, rows / 2);
    let menu_height = menu::height(app, rows);
    let tasks_height = tasks::height(app, main.width, main.height);

    // header | chat | tasks | prompt | menu | input
    let v_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
            Constraint::Min(1),
            Constraint::Length(tasks_height),
            Constraint::Length(prompt_height),
            Constraint::Length(menu_height),
            Constraint::Length(input_height),
        ])
        .split(main);

    header::draw(f, app, theme, v_chunks[0]);
    chat::draw(f, app, theme, v_chunks[1]);
    tasks::draw(f, app, theme, v_chunks[2]);
    prompt::draw(f, app, theme, v_chunks[3]);
    menu::draw(f, app, theme, v_chunks[4]);
    input::draw(f, app, theme, v_chunks[5]);
}
