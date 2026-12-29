use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::app::{App, ChatEntry, trim_message};
use crate::config::theme::Theme;
use crate::line_edit::TAB_SPACES;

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
    title: &str,
    content: &str,
    state: ThinkState,
    width: u16,
) {
    let header = match state {
        ThinkState::Streaming => format!("{title} \u{2026}"),
        ThinkState::Done(_) => title.to_string(),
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
    let body_width = (width as usize).saturating_sub(THINK_GUTTER.width());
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
        let line = raw.replace('\t', TAB_SPACES).replace('\r', "");
        let lead = line.chars().take_while(|c| *c == ' ').count();
        let body = &line[lead..];
        let mut row = " ".repeat(super::wrap_indent(lead, width));
        // Keep the list marker's hanging indent when there is room for it.
        let indent = " ".repeat(super::wrap_indent(lead + list_marker_width(body), width));
        let mut row_w = row.len();
        let mut fresh = true; // nothing but indentation in `row` yet
        for word in body.split(' ') {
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
                if row_w + w(c) > width && !fresh_row(&row) {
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

/// True while `row` holds only indentation.
fn fresh_row(row: &str) -> bool {
    row.chars().all(|c| c == ' ')
}

/// Width of a Markdown list marker ("- ", "* ", "+ ", "12. ", "3) ") that
/// starts `s`, or 0.
fn list_marker_width(s: &str) -> usize {
    let b = s.as_bytes();
    if b.len() >= 2 && matches!(b[0], b'-' | b'*' | b'+') && b[1] == b' ' {
        return 2;
    }
    let digits = b.iter().take_while(|c| c.is_ascii_digit()).count();
    if (1..=3).contains(&digits)
        && b.len() > digits + 1
        && matches!(b[digits], b'.' | b')')
        && b[digits + 1] == b' '
    {
        return digits + 2;
    }
    0
}

/// A message under a speaker label ("you: ", "model: ", "[agent-1] "):
/// the label on the first row, every other row, wrapped ones included,
/// indented to the label's width so the text forms one column.
fn labelled_block<'a>(
    lines: &mut Vec<Line<'a>>,
    label: Span<'a>,
    text: &str,
    style: Style,
    width: u16,
) {
    let width = width as usize;
    let label_w = label.content.width();
    // A label too wide for the screen gives up its column.
    let pad = if label_w * 2 > width { 2 } else { label_w };
    let mut label = Some(label);
    for row in wrap_text(text.trim_end_matches('\n'), width.saturating_sub(pad)) {
        match label.take() {
            Some(l) if pad == label_w => lines.push(Line::from(vec![l, Span::styled(row, style)])),
            Some(l) => {
                lines.push(Line::from(l));
                lines.push(Line::from(Span::styled(
                    format!("{}{row}", " ".repeat(pad)),
                    style,
                )));
            }
            None => lines.push(Line::from(Span::styled(
                format!("{}{row}", " ".repeat(pad)),
                style,
            ))),
        }
    }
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

/// "1m 05s" / "42s".
fn elapsed(since: std::time::Instant) -> String {
    let s = since.elapsed().as_secs();
    if s >= 60 {
        format!("{}m {:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// One line per running subagent: what it is doing and for how long.
fn subagent_status_lines<'a>(lines: &mut Vec<Line<'a>>, app: &App, theme: &Theme) {
    use crate::subagent::Phase;
    let running: Vec<_> = app.subagent_states.iter().filter(|s| !s.done).collect();
    if running.is_empty() {
        return;
    }
    if lines.last().is_some_and(|l| l.width() > 0) {
        lines.push(Line::raw(""));
    }
    for s in running {
        let t = elapsed(s.phase_since);
        let (dot, what) = match s.phase {
            Phase::Waiting => ("\u{25cb}", format!("waiting for the server · {t}")),
            Phase::Reading(pp) => ("\u{25d0}", progress_label(&pp)),
            Phase::Thinking => (
                "\u{25cf}",
                format!(
                    "thinking · {t} · ~{} tokens",
                    crate::api::context::short((s.think_chars / 4) as u64)
                ),
            ),
            Phase::Writing => ("\u{25cf}", format!("writing · {t}")),
            Phase::Tools => ("\u{2699}", format!("running tools · {t}")),
            Phase::Done => continue,
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {dot} agent-{} ", s.index),
                Style::default()
                    .fg(theme.thinking_header)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(what, Style::default().fg(theme.muted)),
        ]));
    }
}

/// The /btw panel: question, progress, answer.
fn btw_lines<'a>(lines: &mut Vec<Line<'a>>, app: &App, theme: &Theme) {
    use crate::app_btw::Phase;
    let Some(b) = &app.btw else {
        return;
    };
    if lines.last().is_some_and(|l| l.width() > 0) {
        lines.push(Line::raw(""));
    }
    let accent = Style::default().fg(theme.accent);
    lines.push(Line::from(vec![
        Span::styled("\u{2500}\u{2500} btw ", accent.add_modifier(Modifier::BOLD)),
        Span::styled(b.question.clone(), Style::default().fg(theme.fg)),
    ]));
    let t = elapsed(b.started);
    let status = match &b.phase {
        Phase::Waiting => Some(format!("waiting for the server · {t}")),
        Phase::Reading(pp) => Some(progress_label(pp)),
        Phase::Thinking => Some(format!(
            "thinking · {t} · ~{} tokens",
            crate::api::context::short((b.thinking_chars / 4) as u64)
        )),
        Phase::Failed(e) => Some(format!("failed: {e}")),
        Phase::Writing | Phase::Done => None,
    };
    if let Some(s) = status {
        lines.push(Line::from(Span::styled(
            format!("   {s}"),
            Style::default()
                .fg(theme.muted)
                .add_modifier(Modifier::ITALIC),
        )));
    }
    for l in b.answer.trim().lines() {
        lines.push(Line::from(Span::styled(
            format!("   {l}"),
            Style::default().fg(theme.fg),
        )));
    }
    if b.phase == Phase::Done && b.answer.trim().is_empty() {
        let why = if b.wanted_tool {
            "(no answer: the model wanted to use a tool)"
        } else {
            "(no answer)"
        };
        lines.push(Line::from(Span::styled(
            format!("   {why}"),
            Style::default().fg(theme.muted),
        )));
    }
    let foot = if b.finished() {
        "\u{2500}\u{2500} Esc to close"
    } else {
        "\u{2500}\u{2500} Esc to cancel"
    };
    lines.push(Line::from(Span::styled(foot, accent)));
}

/// Pinned under everything else: running subagents, the /btw panel, then
/// messages not sent yet (Alt+Enter ones go into the next request, queued
/// ones after the model is done).
fn pending_lines<'a>(lines: &mut Vec<Line<'a>>, app: &App, theme: &Theme, width: u16) {
    subagent_status_lines(lines, app, theme);
    btw_lines(lines, app, theme);
    if let Some(heard) = app.voice.pending() {
        if lines.last().is_some_and(|l| l.width() > 0) {
            lines.push(Line::raw(""));
        }
        let style = Style::default().fg(theme.queued);
        let label = Span::styled("hearing: ", style.add_modifier(Modifier::BOLD));
        labelled_block(lines, label, &heard, style, width);
    }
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
    for item in app.steer_input.iter() {
        labelled_block(
            lines,
            Span::styled(format!("{:>14}", "next request: "), label),
            item,
            text,
            width,
        );
    }
    // Queued messages: their text, then one quiet line saying what they are
    // and how to send them now, hung under the text.
    for item in app.queued_input.iter() {
        labelled_block(lines, Span::raw(format!("{:14}", "")), item, text, width);
    }
    if !app.queued_input.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("{:14}\u{23bf}  Queued \u{b7} ctrl+x ctrl+s to send now", ""),
            Style::default().fg(theme.muted),
        )));
    }
}

/// "Reading prompt 12.3k / 48.0k (25%, 2k cached) · ~1m 20s left".
/// Before the server reports anything: the prompt is read from the cache,
/// or the request waits for the engine (a single turn, taken by background
/// compaction or another chat). The server then sends only keep-alives.
fn waiting_label(secs: u64) -> String {
    match secs {
        0..3 => "Thinking".to_string(),
        3..60 => format!("Waiting for the server · {secs}s"),
        _ => format!("Waiting for the server · {}m {:02}s", secs / 60, secs % 60),
    }
}

fn wait_label(secs: u64) -> String {
    if secs == 0 {
        "Waiting for compaction".to_string()
    } else {
        format!("Waiting for compaction ({secs}s)")
    }
}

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

fn progress_tail(text: &str, width: usize) -> String {
    let start = text.ceil_char_boundary(text.len().saturating_sub(width.min(160)));
    let mut out = String::from(if start > 0 { "…" } else { "" });
    out.extend(
        text[start..]
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c }),
    );
    out
}

fn tool_inputs(
    lines: &mut Vec<Line<'_>>,
    calls: &std::collections::HashMap<u32, crate::api::types::ToolCall>,
    prefix: &str,
    width: usize,
    status: Style,
    text_style: Style,
) {
    if calls.is_empty() {
        return;
    }
    let mut calls: Vec<_> = calls.iter().collect();
    calls.sort_unstable_by_key(|(index, _)| **index);
    for (_, call) in calls {
        let name = &call.function.name;
        let args = &call.function.arguments;
        let name = if name.is_empty() { "tool" } else { name };
        lines.push(Line::styled(
            format!("{prefix}Receiving {name} input · {} bytes", args.len()),
            status,
        ));
        if !args.is_empty() {
            lines.push(Line::styled(progress_tail(args, width), text_style));
        }
    }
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
/// The lines of one chat entry. `live`: a subagent's reasoning still
/// arriving. Owned, so they can be kept between frames (see [`RenderCache`]).
fn entry_lines(
    app: &App,
    theme: &Theme,
    entry: &ChatEntry,
    live: bool,
    area: Rect,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let lines = &mut out;
    let width = area.width as usize;
    let text_style = Style::default().fg(theme.fg);
    match entry {
        ChatEntry::Hidden(text) => {
            if !app.show_prompt {
                return out;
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
            labelled_block(
                lines,
                Span::styled("you: ", Style::default().fg(theme.user_text)),
                text,
                Style::default().fg(theme.fg),
                area.width,
            );
            lines.push(Line::raw(""));
        }
        ChatEntry::Assistant(text) => {
            labelled_block(
                lines,
                Span::styled(
                    format!("{}: ", app.active_model),
                    Style::default().fg(theme.assistant_text),
                ),
                text,
                Style::default().fg(theme.fg),
                area.width,
            );
            lines.push(Line::raw(""));
        }
        ChatEntry::ToolCall {
            name,
            command,
            status,
        } => {
            let (symbol, color) = match status.as_str() {
                // Success is the usual case: quiet. A refusal stands out.
                "allowed" | "ok" => ("✓", theme.muted),
                "denied" => ("✗", theme.tool_denied),
                _ => ("…", theme.muted),
            };
            lines.push(Line::from(vec![
                Span::styled(format!("⚙ {name} "), Style::default().fg(theme.tool_name)),
                Span::styled(symbol, Style::default().fg(color)),
                Span::styled(format!(" {status}"), text_style),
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
                lines.extend(
                    wrap_text(&format!("  {cmd_line}"), width)
                        .into_iter()
                        .map(|row| Line::from(Span::styled(row, text_style))),
                );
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
                lines.extend(
                    wrap_text(&format!("  {output_line}"), width)
                        .into_iter()
                        .map(|row| Line::from(Span::styled(row, text_style))),
                );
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
                return out;
            }
            thinking_block(
                lines,
                theme,
                THINKING_HEADER,
                content,
                ThinkState::Done(*collapsed),
                area.width,
            );
        }
        ChatEntry::SubagentThinking { index, content } => {
            if !app.show_thinking {
                return out;
            }
            let state = if live {
                ThinkState::Streaming
            } else {
                ThinkState::Done(false)
            };
            let title = format!("[agent-{index}] {THINKING_HEADER}");
            thinking_block(lines, theme, &title, content, state, area.width);
        }
        ChatEntry::Styled(rows) => {
            for row in rows {
                let spans: Vec<Span> = row
                    .iter()
                    .map(|(text, tint)| {
                        Span::styled(text.clone(), Style::default().fg(super::tint(theme, *tint)))
                    })
                    .collect();
                lines.push(Line::from(spans));
            }
            lines.push(Line::raw(""));
        }
        ChatEntry::System(text) => {
            for line in text.lines() {
                lines.push(Line::from(Span::styled(
                    line.to_string(),
                    Style::default()
                        .fg(theme.muted)
                        .add_modifier(Modifier::ITALIC),
                )));
            }
            lines.push(Line::raw(""));
        }
        ChatEntry::SubagentOutput { index, text } => {
            labelled_block(
                lines,
                Span::styled(
                    format!("[agent-{index}] "),
                    Style::default().fg(theme.muted),
                ),
                text,
                Style::default().fg(theme.fg),
                area.width,
            );
        }
    }
    out
}

/// Wrapped lines of chat entries, kept between frames: a frame lays out only
/// what is in view, so it costs the same however long the chat has run.
/// Keyed by a hash of the entry (and of the view: width, what is shown).
#[derive(Default)]
pub struct RenderCache {
    view: u64,
    frame: u64,
    blocks: std::collections::HashMap<u64, Laid>,
}

struct Laid {
    lines: Vec<Line<'static>>,
    rows: usize,
    used: u64,
}

fn hash_of(x: &impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    x.hash(&mut h);
    h.finish()
}

/// A check or cross mark drawn plain: the colour ones (✅ ☑ ✔) as ✓, (❌ ❎ ✖) as ✗.
fn mark_of(c: char) -> Option<char> {
    match c {
        '\u{2705}' | '\u{2611}' | '\u{2714}' | '\u{2713}' => Some('\u{2713}'),
        '\u{274C}' | '\u{274E}' | '\u{2716}' | '\u{2717}' => Some('\u{2717}'),
        _ => None,
    }
}

/// Characters that are drawn as colour pictures wherever they appear: the
/// emoji blocks (U+1F000 and up: 🔴 🟢 🚀 🦀 flags, faces, hands) and the
/// older ones in the symbol blocks (⚡ ⭐ ⌚ ⛔ ✨ ❗ and the like).
fn is_emoji(c: char) -> bool {
    let u = c as u32;
    matches!(u,
        0x1F000..=0x1FAFF
        | 0x231A | 0x231B | 0x23E9..=0x23F3 | 0x23F8..=0x23FA
        | 0x25FD | 0x25FE | 0x2614 | 0x2615 | 0x2648..=0x2653 | 0x267F | 0x2693 | 0x26A1
        | 0x26AA | 0x26AB | 0x26BD | 0x26BE | 0x26C4 | 0x26C5 | 0x26CE | 0x26D4 | 0x26EA
        | 0x26F2 | 0x26F3 | 0x26F5 | 0x26FA | 0x26FD
        | 0x270A | 0x270B | 0x2728 | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27B0 | 0x27BF
        | 0x2B1B | 0x2B1C | 0x2B50 | 0x2B55)
}

/// Symbols that are plain text unless an emoji selector (U+FE0F) follows
/// them: ⚠️ ❤️ ➡️ ☀️ and so on.
fn can_be_emoji(c: char) -> bool {
    matches!(c as u32,
        0xA9 | 0xAE | 0x203C | 0x2049 | 0x2122 | 0x2139 | 0x2194..=0x21AA | 0x2300..=0x23FF
        | 0x24C2 | 0x25A0..=0x25FF | 0x2600..=0x27BF | 0x2934 | 0x2935 | 0x2B00..=0x2BFF
        | 0x3030 | 0x303D | 0x3297 | 0x3299)
}

/// Marks that only join or select: the emoji and text selectors, the keycap
/// ring, the tag letters of flag sequences.
fn is_selector(c: char) -> bool {
    matches!(c as u32, 0xFE0E | 0xFE0F | 0x20E3 | 0xE0020..=0xE007F)
}

fn needs_change(c: char) -> bool {
    is_emoji(c) || is_selector(c) || mark_of(c).is_some_and(|m| m != c)
}

/// The word for an emoji, drawn as `[word]`: the colour for coloured
/// circles and squares, what it is used to say for the common signs, and
/// `icon` for the rest.
fn tag_of(c: char) -> &'static str {
    match c as u32 {
        0x1F534 | 0x1F7E5 => "red",
        0x1F7E0 | 0x1F7E7 => "orange",
        0x1F7E1 | 0x1F7E8 => "yellow",
        0x1F7E2 | 0x1F7E9 => "green",
        0x1F535 | 0x1F7E6 | 0x1F499 => "blue",
        0x1F7E3 | 0x1F7EA => "purple",
        0x1F7E4 | 0x1F7EB => "brown",
        0x26AB | 0x2B1B => "black",
        0x26AA | 0x2B1C => "white",
        0x1F6A8 => "alert",
        0x26A0 | 0x1F6A7 => "warning",
        0x1F6D1 | 0x26D4 | 0x1F6AB => "stop",
        0x2757 | 0x2755 | 0x203C | 0x2049 => "!",
        0x2753 | 0x2754 => "?",
        0x2B50 | 0x1F31F => "star",
        0x2728 => "new",
        0x1F525 => "hot",
        0x26A1 => "fast",
        0x1F680 => "launch",
        0x1F4C8 | 0x2B06 | 0x1F53C | 0x2197 => "up",
        0x1F4C9 | 0x2B07 | 0x1F53D | 0x2198 => "down",
        0x27A1 | 0x2192 => "->",
        0x2B05 | 0x2190 => "<-",
        0x1F4B0 | 0x1F4B5 | 0x1F4B8 => "money",
        0x1F3AF => "target",
        0x1F512 => "locked",
        0x1F513 => "unlocked",
        0x1F511 => "key",
        0x1F41B => "bug",
        0x1F527 | 0x1F6E0 => "fix",
        0x1F4CC | 0x1F4CD => "pin",
        0x1F4DD | 0x1F4CB => "note",
        0x1F4CA => "chart",
        0x231A | 0x231B | 0x23F0 | 0x23F1 | 0x23F2 | 0x23F3 | 0x1F550..=0x1F567 => "time",
        0x1F4A1 => "idea",
        0x1F50D | 0x1F50E => "search",
        0x2795 => "+",
        0x2796 => "-",
        0x2139 => "info",
        0x2764 | 0x1F9E1 | 0x1F49B | 0x1F49A | 0x1F49C => "heart",
        0x1F44D => "ok",
        0x1F44E => "no",
        0x1F600..=0x1F64F | 0x1F910..=0x1F92F => "face",
        0x1F1E6..=0x1F1FF => "flag",
        _ => "icon",
    }
}

fn is_skin_tone(c: char) -> bool {
    matches!(c as u32, 0x1F3FB..=0x1F3FF)
}

/// What the screen shows for `s`: colour check and cross marks as plain ones
/// (✅ ☑ as ✓, ❌ ❎ as ✗) and every emoji and pictograph as a word in
/// brackets (🔴 as `[red]`, 🚨 as `[alert]`, ⚠️ as `[warning]`; one the table
/// does not know as `[icon]`; the same one repeated as `[red x2]`; selectors,
/// skin tones and joined sequences count as one). Terminals disagree on how
/// wide such sequences are, and the chat has no use for the pictures. Only
/// the screen changes: the text sent to the model and saved stays as written.
pub fn plain_text(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(needs_change) {
        return std::borrow::Cow::Borrowed(s);
    }
    let chars: Vec<char> = s.chars().collect();
    let starts_emoji = |i: usize| {
        chars.get(i).is_some_and(|&c| {
            is_emoji(c)
                || (can_be_emoji(c)
                    && mark_of(c).is_none()
                    && chars.get(i + 1) == Some(&'\u{FE0F}'))
        })
    };
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(m) = mark_of(c) {
            out.push(m);
            i += 1;
        } else if is_selector(c) {
            i += 1;
        } else if starts_emoji(i) {
            // a run of emoji with nothing between them: one tag for each
            // kind, with a count for the same one repeated
            let mut tags: Vec<(&'static str, usize)> = Vec::new();
            while starts_emoji(i) {
                let base = chars[i];
                let mut tag = tag_of(base);
                i += 1;
                if (0x1F1E6..=0x1F1FF).contains(&(base as u32))
                    && chars
                        .get(i)
                        .is_some_and(|&n| (0x1F1E6..=0x1F1FF).contains(&(n as u32)))
                {
                    i += 1; // a flag is two letters
                    tag = "flag";
                }
                while let Some(&n) = chars.get(i) {
                    if is_selector(n) || is_skin_tone(n) {
                        i += 1;
                    } else if n == '\u{200D}' && starts_emoji(i + 1) {
                        i += 2; // joined: a person with a laptop, a family
                        tag = "icon";
                    } else {
                        break;
                    }
                }
                match tags.last_mut() {
                    Some((t, n)) if *t == tag => *n += 1,
                    _ => tags.push((tag, 1)),
                }
            }
            let words: Vec<String> = tags
                .iter()
                .map(|&(t, n)| {
                    if n > 1 {
                        format!("[{t} x{n}]")
                    } else {
                        format!("[{t}]")
                    }
                })
                .collect();
            out.push_str(&words.join(" "));
        } else {
            out.push(c);
            i += 1;
        }
    }
    std::borrow::Cow::Owned(out)
}

fn plain_symbols(lines: &mut [Line]) {
    for line in lines {
        for span in &mut line.spans {
            if let std::borrow::Cow::Owned(text) = plain_text(&span.content) {
                span.content = text.into();
            }
        }
    }
}

/// Screen rows of `lines` at `width`, wrapped as the chat wraps them.
fn rows_of(lines: &[Line], width: u16) -> usize {
    if lines.is_empty() || width == 0 {
        return lines.len();
    }
    Paragraph::new(lines.to_vec())
        .wrap(Wrap { trim: false })
        .line_count(width)
}

pub fn draw(f: &mut Frame, app: &App, theme: &Theme, area: Rect) {
    // Above the entries: the prompt view, and where earlier entries went.
    let mut head: Vec<Line> = Vec::new();
    let width = area.width as usize;
    let text_style = Style::default().fg(theme.fg);

    if app.show_prompt {
        head.push(Line::from(Span::styled(
            "━━ Prompt: what the model receives at the start of every request (/prompt or Alt+P to hide) ━━",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )));
        for sec in app.prompt_sections() {
            head.push(Line::from(Span::styled(
                format!("── {} ──", sec.title),
                Style::default()
                    .fg(theme.tool_name)
                    .add_modifier(Modifier::BOLD),
            )));
            if sec.body.trim().is_empty() {
                head.push(Line::from(Span::styled(
                    "(empty)",
                    Style::default().fg(theme.muted),
                )));
            }
            for l in sec.body.lines() {
                head.push(Line::from(Span::styled(
                    l.to_string(),
                    Style::default().fg(theme.muted),
                )));
            }
        }
        head.push(Line::from(Span::styled(
            "━━ end of prompt start; the conversation follows ━━",
            Style::default().fg(theme.accent),
        )));
        head.push(Line::raw(""));
    }
    if app.scrollback_dropped > 0 {
        head.push(Line::from(Span::styled(
            format!(
                "\u{22ef} {} earlier entries are in the transcript log ({})",
                app.scrollback_dropped,
                app.transcript_hint()
            ),
            Style::default()
                .fg(theme.muted)
                .add_modifier(Modifier::ITALIC),
        )));
        head.push(Line::raw(""));
    }

    // Last log entry of each subagent: its reasoning block there is live.
    let mut last_agent_entry = std::collections::HashMap::new();
    for (pos, entry) in app.messages.iter().enumerate() {
        if let ChatEntry::SubagentThinking { index, .. } | ChatEntry::SubagentOutput { index, .. } =
            entry
        {
            last_agent_entry.insert(*index, pos);
        }
    }

    // The entries, from the cache: only new or changed ones are laid out.
    let mut cache = app.render_cache.borrow_mut();
    let view = hash_of(&(
        area.width,
        app.show_thinking,
        app.show_prompt,
        &app.active_model,
        format!("{theme:?}"),
    ));
    if cache.view != view {
        cache.blocks.clear();
        cache.view = view;
    }
    cache.frame += 1;
    let frame = cache.frame;
    let mut entries: Vec<(u64, usize)> = Vec::with_capacity(app.messages.len());
    for (pos, entry) in app.messages.iter().enumerate() {
        let live = match entry {
            ChatEntry::SubagentThinking { index, .. } => {
                last_agent_entry.get(index) == Some(&pos)
                    && app
                        .subagent_states
                        .get(*index)
                        .is_some_and(|s| !s.done && s.phase == crate::subagent::Phase::Thinking)
            }
            _ => false,
        };
        let key = hash_of(&(entry, live));
        let block = cache.blocks.entry(key).or_insert_with(|| {
            let mut lines = entry_lines(app, theme, entry, live, area);
            plain_symbols(&mut lines);
            let rows = rows_of(&lines, area.width);
            Laid {
                lines,
                rows,
                used: 0,
            }
        });
        block.used = frame;
        entries.push((key, block.rows));
    }

    // What is not an entry: work in progress, pinned messages.
    let mut lines: Vec<Line> = Vec::new();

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
        // Limit a partial line too: a tool can print megabytes without a newline.
        let start = app
            .tool_output_buffer
            .ceil_char_boundary(app.tool_output_buffer.len().saturating_sub(8192));
        let mut tail: Vec<&str> = app.tool_output_buffer[start..]
            .lines()
            .rev()
            .take(TAIL)
            .collect();
        tail.reverse();
        for line in tail {
            lines.extend(
                wrap_text(line, width)
                    .into_iter()
                    .map(|row| Line::from(Span::styled(row, text_style))),
            );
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
        let waited = app.request_sent.map_or(0, |t| t.elapsed().as_secs());
        let label = match (app.prompt_progress, app.server_wait) {
            (Some(pp), _) => progress_label(&pp),
            (None, Some(secs)) => wait_label(secs),
            (None, None) => waiting_label(waited),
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
                thinking_block(
                    &mut lines,
                    theme,
                    THINKING_HEADER,
                    content,
                    state,
                    area.width,
                );
            }
        }

        // Render assistant text (combined non-think content)
        let combined_text = trim_message(&combined_text);
        if !combined_text.is_empty() {
            labelled_block(
                &mut lines,
                Span::styled(
                    format!("{}: ", app.active_model),
                    Style::default().fg(theme.assistant_text),
                ),
                combined_text,
                Style::default().fg(theme.fg),
                area.width,
            );
        }
    }

    let status = Style::default().fg(theme.muted);
    tool_inputs(
        &mut lines,
        &app.assembling_tool_calls,
        "",
        width,
        status,
        text_style,
    );
    for state in app.subagent_states.iter().filter(|s| !s.done) {
        let prefix = format!("[agent-{}] ", state.index);
        tool_inputs(
            &mut lines,
            &state.assembling_tool_calls,
            &prefix,
            width,
            status,
            text_style,
        );
        if state.output_bytes > 0 {
            lines.push(Line::styled(
                format!(
                    "{prefix}{} bytes of output · {}",
                    state.output_bytes,
                    progress_tail(state.output_tail.trim_end(), width)
                ),
                status,
            ));
        }
    }
    if let Some((name, started)) = &app.running_tool {
        let bytes = app.tool_output_buffer.len();
        let elapsed = elapsed(*started);
        let detail = if bytes > 0 {
            format!("{bytes} bytes of output shown")
        } else {
            "waiting for output".into()
        };
        lines.push(Line::styled(
            format!("Running {name} · {elapsed} · {detail}"),
            status,
        ));
    }
    if let Some(job) = &app.compaction {
        use crate::app_context::SummaryProgress;
        let phase = match *job.progress.borrow() {
            SummaryProgress::Waiting => "waiting for model".to_owned(),
            SummaryProgress::Reading(pp) => progress_label(&pp),
            SummaryProgress::Reasoning(n) => format!("reasoning · {n} bytes"),
            SummaryProgress::Writing(n) => format!("writing summary · {n} bytes"),
        };
        lines.push(Line::styled(
            format!("Compacting · {} · {phase}", elapsed(job.started)),
            status,
        ));
    }
    pending_lines(&mut lines, app, theme, area.width);

    let visible_height = area.height.saturating_sub(2) as usize;
    plain_symbols(&mut head);
    plain_symbols(&mut lines);
    let head_rows = rows_of(&head, area.width);
    let tail_rows = rows_of(&lines, area.width);
    let total = head_rows + entries.iter().map(|(_, r)| r).sum::<usize>() + tail_rows;
    let max_scroll = total.saturating_sub(visible_height);
    app.chat_max_scroll.set(max_scroll);
    app.chat_view_height.set(visible_height);
    let top = app.scroll_top.unwrap_or(max_scroll).min(max_scroll);
    let back = max_scroll - top;

    // Only the parts in view go to the paragraph, from the one holding the
    // top row; `offset` is that row within it.
    let mut segments: Vec<(&[Line], usize)> = Vec::with_capacity(entries.len() + 2);
    segments.push((&head, head_rows));
    for (key, rows) in &entries {
        segments.push((&cache.blocks[key].lines, *rows));
    }
    segments.push((&lines, tail_rows));
    let end = top + visible_height;
    let mut shown: Vec<Line> = Vec::new();
    let mut offset = 0;
    let mut at = 0;
    for (part, rows) in segments {
        if rows > 0 && at + rows > top && at < end {
            let mut rest = part.iter();
            if shown.is_empty() {
                // Whole lines above the view are left out, so the offset
                // stays within one line: the paragraph counts rows in u16,
                // and past 65535 its drawing wraps around to nothing (a
                // blank chat once it grew that tall).
                let mut skip = top - at;
                for line in rest.by_ref() {
                    let r = rows_of(std::slice::from_ref(line), area.width);
                    if r > skip {
                        offset = skip;
                        shown.push(line.clone());
                        break;
                    }
                    skip -= r;
                }
            }
            shown.extend(rest.cloned());
            // Every line takes a row at least: no more can be in view.
            shown.truncate(offset + visible_height);
        }
        at += rows;
        if at >= end {
            break;
        }
    }

    let mut block = Block::default()
        .borders(Borders::TOP | Borders::BOTTOM)
        .border_style(Style::default().fg(theme.border));
    if back > 0 {
        block = block.title_bottom(Span::styled(
            format!(" \u{2193} {back} more lines \u{b7} PgDn / End "),
            Style::default().fg(theme.accent),
        ));
    }
    let chat = Paragraph::new(shown)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((offset.min(u16::MAX as usize) as u16, 0));
    f.render_widget(chat, area);

    // Forget blocks of entries no longer shown (edited, gone, other width).
    if cache.blocks.len() > entries.len() * 2 + 64 {
        cache.blocks.retain(|_, b| b.used == frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_check_marks_are_drawn_plain() {
        assert_eq!(
            plain_text("1. \u{2705} audit\n2. \u{274C} gate \u{2611}\u{FE0F} \u{2714}\u{FE0F}"),
            "1. \u{2713} audit\n2. \u{2717} gate \u{2713} \u{2713}"
        );
        assert!(matches!(
            plain_text("no marks \u{2713} \u{2717}"),
            std::borrow::Cow::Borrowed(_)
        ));
        let mut lines = vec![Line::from(vec![
            Span::raw("  \u{2705} "),
            Span::styled("done", Style::default()),
        ])];
        plain_symbols(&mut lines);
        assert_eq!(lines[0].spans[0].content, "  \u{2713} ");
        assert_eq!(lines[0].width(), 8, "one column for the mark, not two");
    }

    #[test]
    fn emoji_and_pictographs_are_drawn_as_words() {
        for (from, to) in [
            (
                "### \u{1F534}\u{1F534} F10 \u{2014} THE VENUE",
                "### [red x2] F10 \u{2014} THE VENUE",
            ),
            ("\u{1F534} first", "[red] first"),
            ("a \u{1F7E2} b", "a [green] b"),
            ("status:\u{1F534}", "status:[red]"),
            ("\u{1F534}\u{1F7E2}\u{1F534}", "[red] [green] [red]"),
            (
                "fast \u{26A1} and \u{2B50} and \u{231A}",
                "fast [fast] and [star] and [time]",
            ),
            ("\u{1F6A8} stop", "[alert] stop"),
            ("warn \u{26A0}\u{FE0F} here", "warn [warning] here"),
            ("heart \u{2764}\u{FE0F}!", "heart [heart]!"),
            ("team \u{1F469}\u{200D}\u{1F4BB} ok", "team [icon] ok"),
            ("hand \u{1F44D}\u{1F3FD} ok", "hand [ok] ok"),
            ("flag \u{1F1FA}\u{1F1E6} ok", "flag [flag] ok"),
            ("a \u{1F980} b", "a [icon] b"),
            ("1\u{FE0F}\u{20E3} one", "1 one"),
        ] {
            assert_eq!(plain_text(from), to, "{from:?}");
        }
        // ordinary text and symbols stay: letters, arrows, boxes, dashes, bullets, the plain warning sign
        let keep = "Привіт \u{2192} a \u{2500}\u{2502} \u{2022} \u{25CF} \u{26A0} caf\u{e9} \u{2764} \u{200D}x";
        assert!(
            matches!(plain_text(keep), std::borrow::Cow::Borrowed(_)),
            "{keep}"
        );
        // in the chat's lines, and widths follow
        let mut lines = vec![Line::from(vec![
            Span::raw("\u{1F534} red "),
            Span::raw("dot"),
        ])];
        plain_symbols(&mut lines);
        assert_eq!(lines[0].spans[0].content, "[red] red ");
        assert_eq!(lines[0].width(), 13);
    }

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

    fn render(app: &App, width: u16, height: u16) -> String {
        use ratatui::{Terminal, backend::TestBackend};
        let theme = Theme::from_config("dark", &Default::default());
        let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
        t.draw(|f| draw(f, app, &theme, f.area())).unwrap();
        let b = t.backend().buffer().clone();
        (0..b.area.height)
            .map(|y| {
                let row: String = (0..b.area.width).map(|x| b[(x, y)].symbol()).collect();
                row.trim_end().to_string() + "\n"
            })
            .collect()
    }

    fn test_app() -> App {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(Default::default(), Default::default(), tx, None).unwrap()
    }

    #[test]
    fn live_argument_preview_is_bounded_and_cleared_on_stop() {
        use crate::api::client::StreamEvent;
        use crate::api::types::{DeltaFunctionCall, DeltaToolCall};
        let mut app = test_app();
        let args = format!("{} tail", "🦀".repeat(100));
        app.handle_stream_event(StreamEvent::ToolCallDelta(DeltaToolCall {
            index: 0,
            id: None,
            call_type: None,
            function: Some(DeltaFunctionCall {
                name: Some("write_file".into()),
                arguments: Some(args),
            }),
        }));
        let screen = render(&app, 60, 16);
        assert!(screen.contains("Receiving write_file input · 405 bytes"));
        assert!(screen.contains("tail"));
        app.stop_turn();
        assert!(!render(&app, 60, 16).contains("Receiving write_file"));
    }

    #[tokio::test]
    async fn subagent_reasoning_streams_live_with_a_status_line() {
        use crate::api::client::StreamEvent;
        use crate::subagent::{Phase, SubagentState};
        let mut app = test_app();
        app.show_thinking = true;
        app.subagent_states = vec![
            SubagentState::new(0, None, "a"),
            SubagentState::new(1, None, "b"),
        ];
        app.subagents_pending = 2;
        app.handle_subagent_stream(0, StreamEvent::Token(String::new()));
        assert!(app.messages.is_empty(), "no empty agent line");
        app.handle_subagent_stream(0, StreamEvent::Reasoning("Let me look ".into()));
        app.handle_subagent_stream(0, StreamEvent::Reasoning("at the files.".into()));
        assert_eq!(app.messages.len(), 1, "one growing block");
        assert_eq!(app.subagent_states[0].phase, Phase::Thinking);
        let out = render(&app, 90, 20);
        assert!(out.contains("[agent-0] Reasoning …"), "{out}");
        assert!(out.contains("│ Let me look at the files."), "{out}");
        assert!(out.contains("● agent-0 thinking"), "{out}");
        assert!(out.contains("○ agent-1 waiting for the server"), "{out}");

        app.handle_subagent_stream(0, StreamEvent::Token("Found it.".into()));
        assert_eq!(app.subagent_states[0].phase, Phase::Writing);
        let out = render(&app, 90, 20);
        assert!(
            out.contains("[agent-0] Reasoning\n"),
            "finished block: {out}"
        );
        assert!(out.contains("[agent-0] Found it."), "{out}");
        app.handle_subagent_stream(0, StreamEvent::Done);
        assert!(app.subagent_states[0].done);
        let out = render(&app, 90, 20);
        assert!(
            !out.contains("agent-0 writing") && !out.contains("agent-0 thinking"),
            "{out}"
        );

        app.show_thinking = false;
        assert!(!render(&app, 90, 20).contains("[agent-0] Reasoning"));
    }

    /// The chat drawn without the cache or windowing: every entry's lines
    /// in one paragraph, scrolled to `top`.
    fn render_whole(app: &App, width: u16, height: u16, top: usize) -> String {
        use ratatui::{Terminal, backend::TestBackend};
        let theme = Theme::from_config("dark", &Default::default());
        let area = Rect::new(0, 0, width, height);
        let mut all: Vec<Line> = Vec::new();
        for e in &app.messages {
            all.extend(entry_lines(app, &theme, e, false, area));
        }
        let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
        t.draw(|f| {
            let chat = Paragraph::new(all)
                .block(Block::default().borders(Borders::TOP | Borders::BOTTOM))
                .wrap(Wrap { trim: false })
                .scroll((top as u16, 0));
            f.render_widget(chat, f.area());
        })
        .unwrap();
        let b = t.backend().buffer().clone();
        (1..b.area.height - 1)
            .map(|y| {
                let row: String = (0..b.area.width).map(|x| b[(x, y)].symbol()).collect();
                row.trim_end().to_string() + "\n"
            })
            .collect()
    }

    #[tokio::test]
    async fn long_chats_scroll_and_changed_entries_are_drawn_again() {
        let mut app = test_app();
        for i in 0..400 {
            app.messages.push(ChatEntry::User(format!(
                "message {i} {}",
                "word ".repeat(i % 30)
            )));
            if i % 7 == 0 {
                app.messages
                    .push(ChatEntry::System(format!("note {i}\nsecond line")));
            }
        }
        app.messages.push(ChatEntry::ToolCall {
            name: "shell".into(),
            command: "ls".into(),
            status: "pending".into(),
        });
        let out = render(&app, 70, 20);
        assert!(out.contains("\u{2699} shell \u{2026} pending"), "{out}");
        assert!(!out.contains("message 0 "));
        let max = app.chat_max_scroll.get();
        assert!(max > 400, "{max}");
        // Any scroll position shows exactly what drawing everything shows.
        for top in [0, 1, 7, max / 3, max / 2 + 1, max - 1, max] {
            app.scroll_top = Some(top);
            let shown = render(&app, 70, 20);
            let rows: String = shown
                .lines()
                .skip(1)
                .take(18)
                .map(|l| format!("{l}\n"))
                .collect();
            assert_eq!(rows, render_whole(&app, 70, 20, top), "at {top}");
        }
        app.scroll_top = Some(0);
        assert!(render(&app, 70, 20).contains("you: message 0"));
        // An entry changed in place is laid out again.
        app.scroll_top = None;
        if let Some(ChatEntry::ToolCall { status, .. }) = app.messages.last_mut() {
            *status = "allowed".into();
        }
        let out = render(&app, 70, 20);
        assert!(out.contains("\u{2699} shell \u{2713} allowed"), "{out}");
        // Narrower: everything is wrapped again.
        let out = render(&app, 40, 20);
        assert!(out.contains("\u{2699} shell \u{2713} allowed"), "{out}");
        assert!(app.chat_max_scroll.get() > max, "more rows when narrower");
    }

    /// After 6 hours a chat was over 65535 rows tall and went blank: the
    /// paragraph's u16 row count wrapped around.
    #[tokio::test]
    async fn a_chat_taller_than_u16_rows_still_shows() {
        let mut app = test_app();
        for i in 0..900 {
            let body: String = (0..99).map(|j| format!("entry {i} line {j}\n")).collect();
            app.messages.push(ChatEntry::System(body));
        }
        // One entry taller than u16 on its own, too.
        let tall: String = (0..70_000).map(|j| format!("tall line {j}\n")).collect();
        app.messages.push(ChatEntry::System(tall));
        app.messages.push(ChatEntry::User("the latest".into()));
        let out = render(&app, 80, 20);
        assert!(out.contains("you: the latest"), "{out}");
        assert!(app.chat_max_scroll.get() > 150_000);
        // Inside the tall entry, past row 65535 of it.
        app.scroll_top = Some(90_000 + 68_000);
        let out = render(&app, 80, 20);
        assert!(out.contains("tall line 68000"), "{out}");
        // Between entries, past row 65535 of the chat.
        app.scroll_top = Some(70_000);
        let out = render(&app, 80, 20);
        assert!(out.contains("entry 700 line 0"), "{out}");
    }

    #[tokio::test]
    async fn btw_panel_and_queue_are_pinned_at_the_bottom_in_order() {
        use crate::api::client::StreamEvent;
        let mut app = test_app();
        app.messages.push(ChatEntry::User("hello".into()));
        app.queued_input.push("later please".into());
        app.steer_input.push("also this".into());
        // No real server: port 9 refuses connections.
        app.api_client
            .set_server(crate::config::settings::ServerConfig {
                name: "none".into(),
                url: "http://127.0.0.1:9/v1".into(),
                api_key: None,
            });
        app.start_btw(Some("which file?"));
        let id = app.btw.as_ref().unwrap().id;
        let out = render(&app, 90, 20);
        assert!(out.contains("── btw which file?"), "{out}");
        assert!(out.contains("waiting for the server"), "{out}");
        app.handle_btw_event(id, StreamEvent::Token("src/main.rs".into()));
        app.handle_btw_event(id, StreamEvent::Done);
        let out = render(&app, 90, 20);
        let at = |s: &str| out.find(s).unwrap_or_else(|| panic!("{s} missing: {out}"));
        assert!(at("you: hello") < at("── btw"));
        assert!(at("── btw") < at("src/main.rs"));
        assert!(at("src/main.rs") < at("Esc to close"));
        assert!(at("Esc to close") < at("next request: also this"));
        assert!(at("next request: also this") < at("later please"));
        assert!(at("later please") < at("\u{23bf}  Queued \u{b7} ctrl+x ctrl+s to send now"));
        assert!(!out.contains("queued:"));
        app.close_btw();
        assert!(!render(&app, 90, 20).contains("btw"));
    }

    #[test]
    fn the_waiting_line_counts_once_it_is_long() {
        assert_eq!(waiting_label(1), "Thinking");
        assert_eq!(waiting_label(12), "Waiting for the server · 12s");
        assert_eq!(waiting_label(125), "Waiting for the server · 2m 05s");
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

    #[test]
    fn deep_tab_indentation_is_shortened_on_every_row() {
        assert_eq!(
            wrap_text("\t\tabcd efgh ijkl", 8),
            ["    abcd", "    efgh", "    ijkl"]
        );
        assert_eq!(wrap_text("\t日本語", 2), ["日", "本", "語"]);
    }

    #[test]
    fn tab_indented_reply_wraps_identically_before_and_after_completion() {
        let mut app = test_app();
        app.active_model = "m".into();
        app.streaming_buffer = "\n\tabcd efgh ijkl".into();

        let expected = ["m:     abcd", "       efgh", "       ijkl"];
        let streaming = render(&app, 11, 10);
        assert!(
            streaming.lines().skip(1).take(3).eq(expected),
            "{streaming}"
        );

        app.handle_stream_event(crate::api::client::StreamEvent::Done);
        let complete = render(&app, 11, 10);
        assert!(complete.lines().skip(1).take(3).eq(expected), "{complete}");
    }

    #[test]
    fn tab_indented_tool_output_retains_its_indent_when_wrapped() {
        let mut app = test_app();
        app.tool_output_buffer = "\tabcd efgh ijkl".into();
        let streaming = render(&app, 12, 10);
        assert!(
            streaming
                .lines()
                .skip(1)
                .take(3)
                .eq(["    abcd", "    efgh", "    ijkl"]),
            "{streaming}"
        );

        app.tool_output_buffer.clear();
        app.messages
            .push(ChatEntry::ToolOutput("\tabcd efgh ijkl".into()));
        let complete = render(&app, 12, 10);
        assert!(
            complete
                .lines()
                .skip(1)
                .take(3)
                .eq(["      abcd", "      efgh", "      ijkl"]),
            "{complete}"
        );
    }

    #[test]
    fn list_items_hang_under_their_text() {
        assert_eq!(
            wrap_text("- **Blocker**: every call failed", 16),
            ["- **Blocker**:", "  every call", "  failed"]
        );
        assert_eq!(
            wrap_text("12. one two three", 9),
            ["12. one", "    two", "    three"]
        );
        // Not list markers: no hang.
        assert_eq!(wrap_text("-x y z", 4), ["-x y", "z"]);
        assert_eq!(wrap_text("2026. was a year", 8), ["2026.", "was a", "year"]);
        assert_eq!(list_marker_width("1234. x"), 0);
    }

    #[test]
    fn long_reply_lines_stay_in_the_text_column() {
        let mut app = test_app();
        app.active_model = "m".into();
        app.messages
            .push(ChatEntry::User("short\nalso short".into()));
        app.messages.push(ChatEntry::Assistant(
            "## Title\n- first point that is long enough to wrap twice on a narrow screen\nend"
                .into(),
        ));
        app.messages.push(ChatEntry::SubagentOutput {
            index: 2,
            text: "agent words wrap here too ok".into(),
        });
        let screen = render(&app, 30, 20);
        let rows: Vec<&str> = screen.lines().collect();
        let col = |needle: &str| {
            let r = rows
                .iter()
                .find(|r| r.contains(needle))
                .unwrap_or_else(|| panic!("{needle}: {screen}"));
            r.find(needle).unwrap()
        };
        assert_eq!(col("also short"), "you: ".len(), "{screen}");
        assert_eq!(col("## Title"), "m: ".len(), "{screen}");
        assert_eq!(col("- first"), "m: ".len(), "{screen}");
        // the list item's continuation rows hang under its text
        assert_eq!(col("enough"), "m: - ".len(), "{screen}");
        assert_eq!(col("end"), "m: ".len(), "{screen}");
        assert_eq!(col("here too"), "[agent-2] ".len(), "{screen}");
        for r in &rows {
            let t = r.trim_start();
            assert!(
                t.is_empty()
                    || r.len() - t.len() >= 3
                    || t.starts_with("m: ")
                    || t.starts_with("you: ")
                    || t.starts_with("[agent-")
                    || t.starts_with('─'),
                "row at column 0: {r:?}\n{screen}"
            );
        }
    }
}
