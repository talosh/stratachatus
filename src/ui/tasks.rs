//! The task list, as a strip between the chat and the input: tasks flow left
//! to right in order, joined by arrows, wrapping onto a few rows at most.
//!
//! ```text
//! ── Tasks 2/5 ─────────────────────────────────────────────
//!  ✓ 1 Read config → ✓ 2 Fix parser → ▸ 3 Write tests → 4 Docs
//!  → 5 Commit
//! ```

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, TodoItem};
use crate::config::theme::Theme;

/// Longest a single task may be on screen, in columns.
const MAX_TASK_WIDTH: usize = 48;
const ARROW: &str = " \u{2192} ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Done,
    Current,
    Todo,
    Arrow,
    More,
}

type Row = Vec<(String, Kind)>;

/// Rows of task text the strip may use on a screen this tall.
fn max_rows(screen_rows: u16) -> usize {
    match screen_rows {
        0..=19 => 1,
        20..=35 => 2,
        _ => 3,
    }
}

/// Height of the strip: none without tasks, else its rows plus the title rule.
pub fn height(app: &App, width: u16, screen_rows: u16) -> u16 {
    if app.todo_items.is_empty() {
        return 0;
    }
    let rows = layout(&app.todo_items, inner_width(width), max_rows(screen_rows));
    rows.len() as u16 + 1
}

fn inner_width(width: u16) -> usize {
    (width as usize).saturating_sub(1).max(10)
}

/// One chip per task, numbered from 1; the first unfinished one is current.
fn chips(items: &[TodoItem], width: usize) -> Vec<(String, Kind)> {
    let current = items.iter().position(|t| !t.done);
    let limit = MAX_TASK_WIDTH.min(width.saturating_sub(6)).max(4);
    items
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let text = truncate(t.text.trim(), limit);
            if t.done {
                (format!("\u{2713} {} {text}", i + 1), Kind::Done)
            } else if Some(i) == current {
                (format!("\u{25b8} {} {text}", i + 1), Kind::Current)
            } else {
                (format!("{} {text}", i + 1), Kind::Todo)
            }
        })
        .collect()
}

/// Lay chips out in rows of `width`, arrows between them. An arrow stays at
/// the end of a row so a wrapped row reads as "continued".
fn flow(chips: &[(String, Kind)], width: usize) -> Vec<Row> {
    let mut rows: Vec<Row> = vec![Vec::new()];
    let mut used = 0;
    for (i, (text, kind)) in chips.iter().enumerate() {
        let w = text.width();
        if used > 0 && used + w > width {
            rows.push(Vec::new());
            used = 0;
        }
        let row = rows.last_mut().expect("never empty");
        row.push((text.clone(), *kind));
        used += w;
        let sep = match chips.get(i + 1) {
            None => continue,
            Some((_, Kind::More)) => "  ",
            Some(_) => ARROW,
        };
        row.push((sep.to_string(), Kind::Arrow));
        used += sep.width();
    }
    rows
}

/// The rows to show: everything if it fits; otherwise finished tasks before
/// the current one fold into "✓ 1–k done", and what still does not fit ends
/// in "+N more".
fn layout(items: &[TodoItem], width: usize, max_rows: usize) -> Vec<Row> {
    let mut all = chips(items, width);
    let rows = flow(&all, width);
    if rows.len() <= max_rows {
        return rows;
    }
    let lead_done = items.iter().take_while(|t| t.done).count();
    if lead_done > 1 {
        all.splice(
            0..lead_done,
            [(format!("\u{2713} 1\u{2013}{lead_done} done"), Kind::Done)],
        );
    }
    let mut keep = all.len();
    loop {
        let mut shown = all[..keep].to_vec();
        if keep < all.len() {
            shown.push((format!("+{} more", all.len() - keep), Kind::More));
        }
        let rows = flow(&shown, width);
        if rows.len() <= max_rows || keep <= 1 {
            return rows;
        }
        keep -= 1;
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        if out.width() + unicode_width::UnicodeWidthChar::width(c).unwrap_or(0) + 1 > max {
            break;
        }
        out.push(c);
    }
    out.push('\u{2026}');
    out
}

#[cfg(not(tarpaulin_include))]
pub fn draw(f: &mut Frame, app: &App, theme: &Theme, area: Rect) {
    if area.height == 0 {
        return;
    }
    let done = app.todo_items.iter().filter(|t| t.done).count();
    let rows = layout(
        &app.todo_items,
        inner_width(area.width),
        area.height.saturating_sub(1) as usize,
    );
    let lines: Vec<Line> = rows
        .into_iter()
        .map(|row| {
            let mut spans = vec![Span::raw(" ")];
            spans.extend(row.into_iter().map(|(text, kind)| {
                let style = match kind {
                    Kind::Done => Style::default().fg(theme.tool_ok),
                    Kind::Current => Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD),
                    Kind::Todo => Style::default().fg(theme.fg),
                    Kind::Arrow | Kind::More => Style::default().fg(theme.muted),
                };
                Span::styled(text, style)
            }));
            Line::from(spans)
        })
        .collect();
    let block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(theme.border))
        .title(Span::styled(
            format!(" Tasks {done}/{} ", app.todo_items.len()),
            Style::default().fg(theme.muted),
        ));
    f.render_widget(Paragraph::new(lines).block(block), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(spec: &[(&str, bool)]) -> Vec<TodoItem> {
        spec.iter()
            .map(|(t, d)| TodoItem {
                text: t.to_string(),
                done: *d,
            })
            .collect()
    }

    fn text(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|r| r.iter().map(|(t, _)| t.as_str()).collect::<String>())
            .collect()
    }

    #[test]
    fn tasks_read_in_order_with_the_current_one_marked() {
        let list = items(&[
            ("Read config", true),
            ("Fix parser", false),
            ("Docs", false),
        ]);
        let rows = layout(&list, 80, 3);
        assert_eq!(
            text(&rows),
            ["\u{2713} 1 Read config \u{2192} \u{25b8} 2 Fix parser \u{2192} 3 Docs"]
        );
        assert_eq!(rows[0][2].1, Kind::Current);
    }

    #[test]
    fn rows_wrap_within_width_with_the_arrow_at_the_end() {
        let list = items(&[("aaaa", false), ("bbbb", false), ("cccc", false)]);
        let rows = layout(&list, 16, 3);
        assert!(
            text(&rows).iter().all(|r| r.width() <= 16),
            "{:?}",
            text(&rows)
        );
        assert_eq!(text(&rows)[0], "\u{25b8} 1 aaaa \u{2192} ");
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn overflow_folds_finished_tasks_then_counts_the_rest() {
        let mut spec: Vec<(String, bool)> =
            (1..=12).map(|i| (format!("task {i}"), i <= 5)).collect();
        spec[11].0 = "x".repeat(200); // long text is cut
        let list: Vec<TodoItem> = spec
            .iter()
            .map(|(t, d)| TodoItem {
                text: t.clone(),
                done: *d,
            })
            .collect();
        let rows = layout(&list, 40, 2);
        let t = text(&rows);
        assert!(rows.len() <= 2, "{t:?}");
        assert!(
            t[0].starts_with("\u{2713} 1\u{2013}5 done \u{2192} \u{25b8} 6 task 6"),
            "{t:?}"
        );
        assert!(t.last().unwrap().contains(" more"), "{t:?}");
        // Single row on a short screen still shows the current task.
        let one = text(&layout(&list, 40, 1));
        assert_eq!(one.len(), 1);
        assert!(one[0].contains("\u{25b8} 6"), "{one:?}");
    }

    #[test]
    fn a_long_task_is_truncated_to_fit() {
        let list = items(&[(&"word ".repeat(40), false)]);
        let rows = layout(&list, 30, 3);
        assert_eq!(rows.len(), 1);
        assert!(text(&rows)[0].width() <= 30 && text(&rows)[0].ends_with('\u{2026}'));
    }

    #[tokio::test]
    async fn strip_renders_under_a_titled_rule() {
        use ratatui::{Terminal, backend::TestBackend};
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(Default::default(), Default::default(), tx, None).unwrap();
        assert_eq!(height(&app, 40, 40), 0);
        app.todo_items = items(&[
            ("Read config", true),
            ("Fix parser", false),
            ("Write the docs", false),
        ]);
        let theme = Theme::from_config("dark", &Default::default());
        let h = height(&app, 40, 40);
        assert_eq!(h, 3);
        let mut t = Terminal::new(TestBackend::new(40, h)).unwrap();
        t.draw(|f| draw(f, &app, &theme, f.area())).unwrap();
        let b = t.backend().buffer().clone();
        let screen: Vec<String> = (0..b.area.height)
            .map(|y| {
                (0..b.area.width)
                    .map(|x| b[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        println!("{}", screen.join("\n"));
        assert!(screen[0].starts_with(" Tasks 1/3 \u{2500}"), "{screen:?}");
        assert_eq!(
            screen[1],
            " \u{2713} 1 Read config \u{2192} \u{25b8} 2 Fix parser \u{2192}"
        );
        assert_eq!(screen[2], " 3 Write the docs");
    }
}
