pub mod chat;
pub mod header;
pub mod input;
pub mod menu;
pub mod prompt;
pub mod sidebar;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout};

use crate::app::App;
use crate::config::theme::Theme;

#[cfg(not(tarpaulin_include))]
pub fn draw(f: &mut Frame, app: &App, theme: &Theme) {
    // Horizontal split: main area | todo sidebar. The sidebar only takes
    // room while there are tasks, and never on a narrow terminal.
    let area = f.area();
    let sidebar_width = sidebar::width(app, area.width);
    let h_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(1), Constraint::Length(sidebar_width)])
        .split(area);

    let main = h_chunks[0];
    let rows = main.height as usize;
    // At most half the screen; taller input scrolls inside the box.
    let input_height = input::height(app, main.width as usize, (rows / 2).max(1));
    let prompt_height = prompt::height(app, theme, main.width, rows / 2);
    let menu_height = menu::height(app, rows);

    // Vertical split for main area: header | chat | prompt | menu | input
    let v_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(4),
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

    if sidebar_width > 0 {
        sidebar::draw(f, app, theme, h_chunks[1]);
    }
}
