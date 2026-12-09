use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::app::{App, ChatEntry};
use crate::config::theme::Theme;

const THINKING_HEADER: &str = "Reasoning";
/// Left gutter of a reasoning line; every wrapped row gets it.
const THINK_GUTTER: &str = "  \u{2502} ";

#[derive(Clone, Copy)]
enum ThinkState {
    /// Still arriving.
    Streaming,
    /// Finished; `true` shows a one-line preview.
    Done(bool),
}

/// A reasoning block: header, the text wrapped inside a gutter, footer.
/// Wrapped here rather than by the Paragraph so continuation rows keep the
/// gutter instead of starting at column 0 among the reply text.
fn thinking_block<'a>(
    lines: &mut Vec<Line<'a>>,
    theme: &Theme,
    content: &str,
    state: ThinkState,
    width: u16,
) {
    let header = match state {
        ThinkState::Streaming => format!("{THINKING_HEADER} \u{2026}"),
        ThinkState::Done(_) => THINKING_HEADER.to_string(),
    };
    lines.push(Line::from(Span::styled(
        header,
        Style::default()
            .fg(theme.thinking_header)
            .add_modifier(Modifier::BOLD),
    )));
    let border = Style::default().fg(theme.thinking_border);
    let text = Style::default()
        .fg(theme.thinking_text)
        .add_modifier(Modifier::ITALIC);
    let body_width = (width as usize).saturating_sub(THINK_GUTTER.len()).max(10);
    if let ThinkState::Done(true) = state {
        let preview = get_collapsed_preview(content.trim(), body_width.saturating_sub(16));
        lines.push(Line::from(vec![
            Span::styled(THINK_GUTTER, border),
            Span::styled(format!("\u{2026} {preview}"), text.fg(theme.muted)),
        ]));
    } else {
        for row in wrap_text(content.trim_matches('\n'), body_width) {
            lines.push(Line::from(vec![
                Span::styled(THINK_GUTTER, border),
                Span::styled(row, text),
            ]));
        }
    }
    if let ThinkState::Done(_) = state {
        lines.push(Line::from(Span::styled(
            "  \u{2514}\u{2500}\u{2500}",
            border,
        )));
    }
    lines.push(Line::raw(""));
}

/// Word-wrap `text` to `width` display columns. Tabs become spaces, `\r` is
/// dropped, a word longer than the line is split, leading indentation kept.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let w = |c: char| UnicodeWidthChar::width(c).unwrap_or(0);
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let line: String = raw.replace('\t', "    ").replace('\r', "");
        let indent: String = line.chars().take_while(|c| *c == ' ').collect();
        let indent = if indent.len() * 2 > width {
            String::new()
        } else {
            indent
        };
        let mut row = indent.clone();
        let mut row_w = indent.len();
        let mut fresh = true; // nothing but indentation in `row` yet
        for word in line.trim_start_matches(' ').split(' ') {
            let word_w: usize = word.chars().map(w).sum();
            let sep = usize::from(!fresh);
            if !fresh && row_w + sep + word_w > width {
                out.push(std::mem::replace(&mut row, indent.clone()));
                row_w = indent.len();
                fresh = true;
            }
            if !fresh {
                row.push(' ');
                row_w += 1;
            }
            for c in word.chars() {
                if row_w + w(c) > width && row_w > indent.len() {
                    out.push(std::mem::replace(&mut row, indent.clone()));
                    row_w = indent.len();
                }
                row.push(c);
                row_w += w(c);
            }
            fresh = false;
        }
        out.push(row.trim_end().to_string());
    }
    out
}

/// Format tool command for display — extract the most useful information
/// from tool call arguments rather than showing raw JSON.
fn format_tool_command(name: &str, raw: &str) -> String {
    // For shell commands, the command_display is already extracted by app.rs
    // For other tools, try to parse JSON and show key fields concisely
    match name {
        "write_file" | "read_file" | "edit_file" => {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw)
                && let Some(path) = v.get("path").and_then(|p| p.as_str())
            {
                if name == "write_file" {
                    let size = v
                        .get("content")
                        .and_then(|c| c.as_str())
                        .map(|c| c.len())
                        .unwrap_or(0);
                    return format!("{path} ({size} bytes)");
                } else {
                    return path.to_string();
                }
            }
            truncate_display(raw, 120)
        }
        "list_files" => {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw)
                && let Some(path) = v.get("path").and_then(|p| p.as_str())
            {
                return path.to_string();
            }
            truncate_display(raw, 120)
        }
        "todo" => {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw)
                && let Some(items) = v.get("items").and_then(|i| i.as_array())
            {
                return format!("{} items", items.len());
            }
            truncate_display(raw, 120)
        }
        _ => truncate_display(raw, 120),
    }
}

fn truncate_display(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        None => s.to_string(),
        Some((i, _)) => format!("{}...", &s[..i]),
    }
}

/// Parse streaming buffer into thinking blocks and assistant text.
/// Returns (thinking_parts: Vec<(content, is_closed)>, combined_text: String).
fn parse_streaming_think_tags(buffer: &str) -> (Vec<(String, bool)>, String) {
    let mut thinking_parts = Vec::new();
    let mut text = String::new();
    let mut remaining = buffer;

    while !remaining.is_empty() {
        if let Some(think_start) = remaining.find("<think>") {
            text.push_str(&remaining[..think_start]);
            remaining = &remaining[think_start + "<think>".len()..];

            if let Some(think_end) = remaining.find("</think>") {
                thinking_parts.push((remaining[..think_end].to_string(), true));
                remaining = &remaining[think_end + "</think>".len()..];
            } else {
                // Unclosed think tag — still streaming
                thinking_parts.push((remaining.to_string(), false));
                remaining = "";
            }
        } else {
            text.push_str(remaining);
            remaining = "";
        }
    }

    (thinking_parts, text)
}

/// Messages not sent yet, pinned under everything else: Alt+Enter ones go
/// into the next request, queued ones after the model is done.
fn pending_lines<'a>(lines: &mut Vec<Line<'a>>, app: &App, theme: &Theme) {
    if app.steer_input.is_empty() && app.queued_input.is_empty() {
        return;
    }
    if lines.last().is_some_and(|l| l.width() > 0) {
        lines.push(Line::raw(""));
    }
    let label = Style::default()
        .fg(theme.queued)
        .add_modifier(Modifier::BOLD);
    let text = Style::default().fg(theme.queued);
    let groups = [
        (&app.steer_input, "next request: "),
        (&app.queued_input, "queued: "),
    ];
    for (items, tag) in groups {
        for item in items.iter() {
            for (i, l) in item.lines().enumerate() {
                let head = if i == 0 { tag } else { "" };
                lines.push(Line::from(vec![
                    Span::styled(format!("{head:>14}"), label),
                    Span::styled(l.to_string(), text),
                ]));
            }
        }
    }
}

/// "Reading prompt 12.3k / 48.0k (25%, 2k cached) · ~1m 20s left".
fn progress_label(pp: &crate::api::types::PromptProgress) -> String {
    use crate::api::context::short;
    let mut s = format!(
        "Reading prompt {} / {} ({:.0}%",
        short(pp.processed),
        short(pp.total),
        pp.fraction() * 100.0
    );
    if pp.cache > 0 {
        s += &format!(", {} cached", short(pp.cache));
    }
    s.push(')');
    if let Some(secs) = pp.eta_secs().filter(|s| *s > 0) {
        s += &match secs {
            0..60 => format!(" · ~{secs}s left"),
            _ => format!(" · ~{}m {:02}s left", secs / 60, secs % 60),
        };
    }
    s
}

fn get_collapsed_preview(content: &str, max_len: usize) -> String {
    let first_line = content.lines().next().unwrap_or(content);
    let preview = truncate_display(first_line, max_len);
    let line_count = content.lines().count();
    if line_count > 1 {
        format!("{preview} ({line_count} lines)")
    } else {
        preview
    }
}

#[cfg(not(tarpaulin_include))]
pub fn draw(f: &mut Frame, app: &App, theme: &Theme, area: Rect) {
    let mut lines: Vec<Line> = Vec::new();

    if app.show_prompt {
        lines.push(Line::from(Span::styled(
            "━━ Prompt: what the model receives at the start of every request (/prompt or Alt+P to hide) ━━",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )));
        for sec in app.prompt_sections() {
            lines.push(Line::from(Span::styled(
                format!("── {} ──", sec.title),
                Style::default()
                    .fg(theme.tool_name)
                    .add_modifier(Modifier::BOLD),
            )));
            if sec.body.trim().is_empty() {
                lines.push(Line::from(Span::styled(
                    "(empty)",
                    Style::default().fg(theme.muted),
                )));
            }
            for l in sec.body.lines() {
                lines.push(Line::from(Span::styled(
                    l.to_string(),
                    Style::default().fg(theme.muted),
                )));
            }
        }
        lines.push(Line::from(Span::styled(
            "━━ end of prompt start; the conversation follows ━━",
            Style::default().fg(theme.accent),
        )));
        lines.push(Line::raw(""));
    }

    for entry in &app.messages {
        match entry {
            ChatEntry::Hidden(text) => {
                if !app.show_prompt {
                    continue;
                }
                for l in text.lines() {
                    lines.push(Line::from(vec![
                        Span::styled("⇢ ", Style::default().fg(theme.accent)),
                        Span::styled(l.to_string(), Style::default().fg(theme.muted)),
                    ]));
                }
                lines.push(Line::raw(""));
            }
            ChatEntry::User(text) => {
                for (i, line) in text.lines().enumerate() {
                    if i == 0 {
                        lines.push(Line::from(vec![
                            Span::styled("you: ", Style::default().fg(theme.user_text)),
                            Span::styled(line, Style::default().fg(theme.fg)),
                        ]));
                    } else {
                        lines.push(Line::from(Span::styled(
                            format!("      {line}"),
                            Style::default().fg(theme.fg),
                        )));
                    }
                }
                lines.push(Line::raw(""));
            }
            ChatEntry::Assistant(text) => {
                let prefix = format!("{}: ", app.active_model);
                let indent: String = " ".repeat(prefix.len());
                for (i, line) in text.lines().enumerate() {
                    if i == 0 {
                        lines.push(Line::from(vec![
                            Span::styled(prefix.clone(), Style::default().fg(theme.assistant_text)),
                            Span::styled(line, Style::default().fg(theme.fg)),
                        ]));
                    } else {
                        lines.push(Line::from(Span::styled(
                            format!("{indent}{line}"),
                            Style::default().fg(theme.fg),
                        )));
                    }
                }
                lines.push(Line::raw(""));
            }
            ChatEntry::ToolCall {
                name,
                command,
                status,
            } => {
                let status_span = match status.as_str() {
                    "allowed" | "ok" => {
                        Span::styled(format!("✓ {status}"), Style::default().fg(theme.tool_ok))
                    }
                    "denied" => Span::styled(
                        format!("✗ {status}"),
                        Style::default().fg(theme.tool_denied),
                    ),
                    _ => Span::styled(format!("⏳ {status}"), Style::default().fg(theme.muted)),
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("⚙ {name} "), Style::default().fg(theme.tool_name)),
                    status_span,
                ]));
                // Show a concise version of the command — for shell tools
                // show just the command string, for file tools show path only,
                // and truncate very long argument strings.
                // While it waits for approval, all of it must be readable.
                let display = if status == "pending" {
                    command.clone()
                } else {
                    format_tool_command(name, command)
                };
                for cmd_line in display.lines() {
                    lines.push(Line::from(Span::styled(
                        format!("  {cmd_line}"),
                        Style::default().fg(theme.muted),
                    )));
                }
            }
            ChatEntry::ToolOutput(text) => {
                let output_lines: Vec<&str> = text.lines().collect();
                let max_display = 30;
                let truncated = output_lines.len() > max_display;
                let display_lines = if truncated {
                    &output_lines[..max_display]
                } else {
                    &output_lines[..]
                };
                for output_line in display_lines {
                    lines.push(Line::from(Span::styled(
                        format!("  {output_line}"),
                        Style::default().fg(theme.muted),
                    )));
                }
                if truncated {
                    lines.push(Line::from(Span::styled(
                        format!("  ... ({} more lines)", output_lines.len() - max_display),
                        Style::default()
                            .fg(theme.muted)
                            .add_modifier(Modifier::ITALIC),
                    )));
                }
                lines.push(Line::raw(""));
            }
            ChatEntry::Thinking { content, collapsed } => {
                if !app.show_thinking {
                    continue;
                }
                thinking_block(
                    &mut lines,
                    theme,
                    content,
                    ThinkState::Done(*collapsed),
                    area.width,
                );
            }
            ChatEntry::Styled(rows) => {
                for row in rows {
                    let spans: Vec<Span> = row
                        .iter()
                        .map(|(text, tint)| {
                            let color = match tint {
                                crate::app::Tint::Fg => theme.fg,
                                crate::app::Tint::Muted => theme.muted,
                                crate::app::Tint::Accent => theme.accent,
                                crate::app::Tint::Ok => theme.tool_ok,
                                crate::app::Tint::Denied => theme.tool_denied,
                                crate::app::Tint::Tool => theme.tool_name,
                                crate::app::Tint::User => theme.user_text,
                                crate::app::Tint::Thinking => theme.thinking_header,
                                crate::app::Tint::Border => theme.border,
                            };
                            Span::styled(text.clone(), Style::default().fg(color))
                        })
                        .collect();
                    lines.push(Line::from(spans));
                }
                lines.push(Line::raw(""));
            }
            ChatEntry::System(text) => {
                for line in text.lines() {
                    lines.push(Line::from(Span::styled(
                        line,
                        Style::default()
                            .fg(theme.muted)
                            .add_modifier(Modifier::ITALIC),
                    )));
                }
                lines.push(Line::raw(""));
            }
            ChatEntry::SubagentOutput { index, text } => {
                for line in text.lines() {
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("[agent-{index}] "),
                            Style::default().fg(theme.muted),
                        ),
                        Span::styled(line, Style::default().fg(theme.fg)),
                    ]));
                }
            }
        }
    }

    // Streaming tool output (displayed before the command finishes)
    // Only the tail is rendered: the buffer can hold a huge output.
    if !app.tool_output_buffer.is_empty() {
        const TAIL: usize = 30;
        if app.tool_output_lines > TAIL {
            lines.push(Line::from(Span::styled(
                format!("  … {} lines so far", app.tool_output_lines),
                Style::default()
                    .fg(theme.muted)
                    .add_modifier(Modifier::ITALIC),
            )));
        }
        let mut tail: Vec<&str> = app.tool_output_buffer.lines().rev().take(TAIL).collect();
        tail.reverse();
        for line in tail {
            lines.push(Line::from(Span::styled(
                line,
                Style::default().fg(theme.muted),
            )));
        }
    }

    // Show a waiting indicator before the LLM has produced any output
    if app.waiting_for_response && app.streaming_buffer.is_empty() {
        let dots = match app.anim_frame % 4 {
            0 => "\u{2022}",
            1 => "\u{2022}\u{2022}",
            2 => "\u{2022}\u{2022}\u{2022}",
            _ => "\u{2022}\u{2022}",
        };
        let label = match app.prompt_progress {
            Some(pp) => progress_label(&pp),
            None => "Thinking".to_string(),
        };
        lines.push(Line::from(Span::styled(
            format!("{label} {dots}"),
            Style::default()
                .fg(theme.thinking_header)
                .add_modifier(Modifier::ITALIC),
        )));
    }

    // Streaming assistant response with think-tag parsing for live display
    if !app.streaming_buffer.is_empty() {
        let (thinking_parts, combined_text) = parse_streaming_think_tags(&app.streaming_buffer);

        // Render thinking blocks
        if app.show_thinking {
            for (content, closed) in &thinking_parts {
                let state = if *closed {
                    ThinkState::Done(false)
                } else {
                    ThinkState::Streaming
                };
                thinking_block(&mut lines, theme, content, state, area.width);
            }
        }

        // Render assistant text (combined non-think content)
        if !combined_text.trim().is_empty() {
            let prefix = format!("{}: ", app.active_model);
            let indent: String = " ".repeat(prefix.len());
            for (i, line) in combined_text.lines().enumerate() {
                if i == 0 {
                    lines.push(Line::from(vec![
                        Span::styled(prefix.clone(), Style::default().fg(theme.assistant_text)),
                        Span::styled(line.to_string(), Style::default().fg(theme.fg)),
                    ]));
                } else {
                    lines.push(Line::from(Span::styled(
                        format!("{indent}{line}"),
                        Style::default().fg(theme.fg),
                    )));
                }
            }
        }
    }

    pending_lines(&mut lines, app, theme);

    let visible_height = area.height.saturating_sub(2) as usize;

    let chat = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::TOP | Borders::BOTTOM)
                .border_style(Style::default().fg(theme.border)),
        )
        .wrap(Wrap { trim: false });

    let total_visual_lines = chat.line_count(area.width);
    let max_scroll = total_visual_lines.saturating_sub(visible_height);
    app.chat_max_scroll.set(max_scroll);
    app.chat_view_height.set(visible_height);
    let top = app.scroll_top.unwrap_or(max_scroll).min(max_scroll);
    let back = max_scroll - top;
    let scroll = top.min(u16::MAX as usize) as u16;

    let chat = if back > 0 {
        chat.block(
            Block::default()
                .borders(Borders::TOP | Borders::BOTTOM)
                .border_style(Style::default().fg(theme.border))
                .title_bottom(Span::styled(
                    format!(" ↓ {back} more lines · PgDn / End "),
                    Style::default().fg(theme.accent),
                )),
        )
    } else {
        chat
    };
    f.render_widget(chat.scroll((scroll, 0)), area);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_never_splits_a_character() {
        for pad in 0..4 {
            let s = format!("{}{}", "a".repeat(pad), "Привіт🦀".repeat(40));
            for max in [1, 60, 119, 120, 121] {
                let t = truncate_display(&s, max);
                assert_eq!(t.chars().count(), max + 3);
                get_collapsed_preview(&s, max);
            }
        }
        assert_eq!(truncate_display("short", 120), "short");
    }

    #[test]
    fn progress_label_reads_well() {
        use crate::api::types::PromptProgress;
        let pp = PromptProgress {
            total: 48_000,
            cache: 2_000,
            processed: 13_500,
            time_ms: 92_000,
        };
        assert_eq!(
            progress_label(&pp),
            "Reading prompt 13.5k / 48.0k (25%, 2.0k cached) · ~4m 36s left"
        );
        let pp = PromptProgress {
            total: 900,
            cache: 0,
            processed: 0,
            time_ms: 0,
        };
        assert_eq!(progress_label(&pp), "Reading prompt 0 / 900 (0%)");
    }

    #[test]
    fn wrap_keeps_rows_within_width() {
        use unicode_width::UnicodeWidthStr;
        let text = "Let me check the   status first.\n\n\tthen Привіт🦀 a supercalifragilisticexpialidocious word\r";
        for width in [1, 5, 12, 40] {
            let rows = wrap_text(text, width);
            assert!(
                rows.iter().all(|r| r.width() <= width.max(2)),
                "{width}: {rows:?}"
            );
            let joined: String = rows.concat().split_whitespace().collect();
            let want: String = text.split_whitespace().collect();
            assert_eq!(joined, want);
        }
        assert_eq!(wrap_text("a b c", 3), ["a b", "c"]);
        assert_eq!(wrap_text("x\n\ny", 10), ["x", "", "y"]);
        assert_eq!(
            wrap_text("  indented line here", 10),
            ["  indented", "  line", "  here"]
        );
    }
}
