use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthChar;

use crate::app::App;
use crate::config::theme::Theme;
use crate::line_edit::TAB_SPACES;

pub const PROMPT: &str = "▸ ";

/// Screen layout of the prompt + input: display rows (hard breaks at '\n',
/// soft wraps at `width` display columns) and the cursor's (column, row).
#[derive(Debug, PartialEq, Eq)]
pub struct InputLayout {
    pub rows: Vec<String>,
    pub cursor: (usize, usize),
}

/// `cursor` is a byte offset into `buf` (already clamped to a char boundary).
pub fn layout(buf: &str, cursor: usize, width: usize) -> InputLayout {
    let width = width.max(1);
    let text = format!("{PROMPT}{buf}");
    let cursor_byte = PROMPT.len() + cursor;
    let mut rows = vec![String::new()];
    let mut col = 0usize;
    let mut cur = None;
    let mut indent = 0;
    let mut in_indent = true;

    for (idx, ch) in text.char_indices() {
        if ch == '\n' {
            if idx == cursor_byte {
                cur = Some((col, rows.len() - 1));
            }
            rows.push(String::new());
            col = 0;
            indent = 0;
            in_indent = true;
            continue;
        }
        let mut w = if ch == '\t' {
            TAB_SPACES.len().min(width)
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(0)
        };
        if idx >= PROMPT.len() && in_indent {
            in_indent = matches!(ch, ' ' | '\t');
            if in_indent {
                indent = super::wrap_indent(indent + w, width);
            }
        }
        if col + w > width && col > 0 {
            col = if in_indent { 0 } else { indent };
            rows.push(" ".repeat(col));
        }
        if idx == cursor_byte {
            cur = Some((col, rows.len() - 1));
        }
        let row = rows.last_mut().unwrap();
        if ch == '\t' {
            w = w.min(width - col);
            row.push_str(&TAB_SPACES[..w]);
        } else {
            row.push(ch);
        }
        col += w;
    }
    let cursor = cur.unwrap_or_else(|| {
        // Cursor at the end; a full last row pushes it to a fresh one.
        if col >= width {
            col = if in_indent { 0 } else { indent };
            rows.push(" ".repeat(col));
        }
        (col, rows.len() - 1)
    });
    InputLayout {
        rows,
        cursor: (cursor.0.min(width - 1), cursor.1),
    }
}

/// Rows the input area needs: text rows (capped at `max_text_rows`, beyond
/// which it scrolls) plus one for the hint line.
pub fn height(app: &App, width: usize, max_text_rows: usize) -> u16 {
    let n = layout(&app.input_buffer, app.input_cursor_pos(), width)
        .rows
        .len();
    (n.min(max_text_rows.max(1)) + 1) as u16
}

#[cfg(not(tarpaulin_include))]
pub fn draw(f: &mut Frame, app: &App, theme: &Theme, area: Rect) {
    let width = area.width as usize;
    if width == 0 || area.height == 0 {
        return;
    }
    let lay = layout(&app.input_buffer, app.input_cursor_pos(), width);
    let visible = (area.height as usize).saturating_sub(1).max(1);
    // Scroll so the cursor row stays visible.
    let first = (lay.cursor.1 + 1).saturating_sub(visible);

    let mut visual_lines: Vec<Line> = Vec::new();
    for (i, row) in lay.rows.iter().enumerate().skip(first).take(visible) {
        if i == 0 && row.starts_with(PROMPT) {
            visual_lines.push(Line::from(vec![
                Span::styled(PROMPT, Style::default().fg(theme.muted)),
                Span::styled(
                    row[PROMPT.len()..].to_string(),
                    Style::default().fg(theme.fg),
                ),
            ]));
        } else {
            visual_lines.push(Line::from(Span::styled(
                row.clone(),
                Style::default().fg(theme.fg),
            )));
        }
    }

    let more = if lay.rows.len() > visible {
        format!(" · {} lines", lay.rows.len())
    } else {
        String::new()
    };
    let hint_style = Style::default().fg(theme.border);
    let mut footer = Vec::new();
    if let Some((badge, on)) = app.live.badge() {
        let color = if on { theme.tool_ok } else { theme.tool_denied };
        footer.push(Span::styled(badge, Style::default().fg(color)));
        footer.push(Span::styled(" · /live  ", hint_style));
    }
    let total = app.todo_items.len();
    if total > 0 {
        let (progress, color) = match app.current_task() {
            Some(index) => (format!("Task {}/{total}", index + 1), theme.accent),
            None => (format!("Tasks {total}/{total} done"), theme.fg),
        };
        footer.push(Span::styled(progress, Style::default().fg(color)));
        footer.push(Span::styled(" · /tasks  ", hint_style));
    }
    footer.push(Span::styled(
        format!(
            "/ commands · {}{more}",
            if !app.queued_input.is_empty() {
                "Ctrl+X Ctrl+S send queue now"
            } else if app.busy() {
                "Enter queue · Alt+Enter send now · Ctrl+J newline"
            } else {
                "Alt+Enter newline"
            }
        ),
        hint_style,
    ));
    visual_lines.push(Line::from(footer));

    f.render_widget(Paragraph::new(visual_lines), area);

    let cursor_x = area.x + lay.cursor.0 as u16;
    let cursor_y = area.y + (lay.cursor.1 - first) as u16;
    f.set_cursor_position((cursor_x, cursor_y));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_progress_shares_the_bottom_row_with_input_hints() {
        use ratatui::{Terminal, backend::TestBackend};

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Default::default(), Default::default(), tx, None).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        let footer = |terminal: &mut Terminal<TestBackend>, app: &App| {
            terminal
                .draw(|f| crate::ui::draw(f, app, &app.theme))
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..buffer.area.width)
                .map(|x| buffer[(x, buffer.area.height - 1)].symbol())
                .collect::<String>()
        };

        assert!(footer(&mut terminal, &app).starts_with("/ commands"));
        app.handle_todo_tool(r#"{"items":["Read config","Fix parser"]}"#);
        app.handle_todo_complete(r#"{"index":0}"#).unwrap();
        assert!(footer(&mut terminal, &app).starts_with("Task 2/2 · /tasks  / commands"));
        app.handle_todo_complete(r#"{"index":1}"#).unwrap();
        assert!(footer(&mut terminal, &app).starts_with("Tasks 2/2 done · /tasks"));
    }

    #[test]
    fn single_row_cursor_at_end() {
        let l = layout("hi", 2, 20);
        assert_eq!(l.rows, ["▸ hi"]);
        assert_eq!(l.cursor, (4, 0));
    }

    #[test]
    fn cursor_in_middle() {
        assert_eq!(layout("hello", 1, 20).cursor, (3, 0));
    }

    #[test]
    fn soft_wrap() {
        // width 5: "▸ abc" fills row 0, "de" on row 1.
        let l = layout("abcde", 5, 5);
        assert_eq!(l.rows, ["▸ abc", "de"]);
        assert_eq!(l.cursor, (2, 1));
        // Cursor before 'd' is at the start of row 1, not past row 0.
        assert_eq!(layout("abcde", 3, 5).cursor, (0, 1));
    }

    #[test]
    fn tab_indented_input_wraps_with_the_cursor_in_the_text_column() {
        let pasted = crate::line_edit::clean_paste("\tabcdefghijk\nnext");
        let l = layout(&pasted, 8, 10);
        assert_eq!(l.rows, ["▸     abcd", "    efghij", "    k", "next"]);
        assert_eq!(l.cursor, (4, 1));
        assert_eq!(layout("\tabcdefghij", 11, 10).cursor, (4, 2));
    }

    #[test]
    fn exactly_full_row_moves_cursor_to_new_row() {
        let l = layout("abc", 3, 5);
        assert_eq!(l.rows, ["▸ abc", ""]);
        assert_eq!(l.cursor, (0, 1));
    }

    #[test]
    fn newlines_are_hard_breaks() {
        let l = layout("one\ntwo\n", 8, 20);
        assert_eq!(l.rows, ["▸ one", "two", ""]);
        assert_eq!(l.cursor, (0, 2));
        // Cursor on the newline itself = end of the first line.
        assert_eq!(layout("one\ntwo", 3, 20).cursor, (5, 0));
        assert_eq!(layout("one\ntwo", 5, 20).cursor, (1, 1));
    }

    #[test]
    fn wide_chars() {
        // '日' is 2 columns: "▸ 日" = 4 cols, next '日' does not fit in 5.
        let l = layout("日日", 6, 5);
        assert_eq!(l.rows, ["▸ 日", "日"]);
        assert_eq!(l.cursor, (2, 1));
    }
}
