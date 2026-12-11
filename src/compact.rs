//! Context compaction: the pure parts (token estimates, where to cut, the
//! summary prompt, assembling the compacted conversation). App drives it.
//!
//! Shape after compaction:
//!   [leading system messages, unchanged]          (system prompt, rules)
//!   user: "<compacted-context> summary ... </compacted-context>"
//!   [verbatim tail: the most recent messages, cut at a turn boundary]
//!
//! The summary request is the current conversation unchanged plus one user
//! instruction, so a server with a prefix cache (strata, llama.cpp) only
//! prefills the instruction instead of the whole history.

use crate::api::types::Message;

/// Rough token count of a text: digits count one token each (Qwen-style
/// tokenizers split numbers into single digits; measured: 36.6k chars of
/// `seq` output = ~36k tokens), everything else ~3.5 bytes per token.
pub fn est_text_tokens(s: &str) -> u64 {
    let digits = s.bytes().filter(u8::is_ascii_digit).count();
    let other = s.len() - digits;
    digits as u64 + (other as f64 / 3.5).ceil() as u64
}

/// Rough token estimate of a message (text + tool calls + per-message
/// overhead), used where the server has not reported real numbers yet.
pub fn est_tokens(m: &Message) -> u64 {
    let mut t = m.content.as_deref().map_or(0, est_text_tokens);
    t += m.reasoning_content.as_deref().map_or(0, est_text_tokens);
    if let Some(ref calls) = m.tool_calls {
        for c in calls {
            t += est_text_tokens(&c.function.name) + est_text_tokens(&c.function.arguments) + 4;
        }
    }
    t + 4
}

/// Byte budget for `max_tokens` of text that looks like `sample`.
pub fn char_budget(sample: &str, max_tokens: u64) -> usize {
    let tokens = est_text_tokens(sample).max(1);
    let bytes_per_token = sample.len() as f64 / tokens as f64;
    (max_tokens as f64 * bytes_per_token) as usize
}

pub fn est_tokens_all(msgs: &[Message]) -> u64 {
    msgs.iter().map(est_tokens).sum()
}

/// Number of leading system messages (system prompt, project rules). They
/// are kept as is; changing them would also invalidate the prompt cache.
pub fn head_len(conv: &[Message]) -> usize {
    conv.iter().take_while(|m| m.role == "system").count()
}

/// Prefix suitable for a separate model request while a tool batch is open.
pub fn complete_prefix(conv: &[Message]) -> &[Message] {
    if let Some((i, calls)) = conv.iter().enumerate().rev().find_map(|(i, msg)| {
        msg.tool_calls
            .as_ref()
            .filter(|calls| msg.role == "assistant" && !calls.is_empty())
            .map(|calls| (i, calls))
    }) {
        let results = &conv[i + 1..];
        if !calls.iter().all(|call| {
            results
                .iter()
                .take_while(|msg| msg.role == "tool")
                .any(|msg| msg.tool_call_id.as_ref() == Some(&call.id))
        }) {
            return &conv[..i];
        }
    }
    conv
}

/// Per-turn recalled-memory block injected by the memory service.
pub fn is_memory_block(m: &Message) -> bool {
    m.role == "system"
        && m.content
            .as_deref()
            .is_some_and(|c| c.starts_with("<memory>"))
}

/// Previous compaction summary (so a second compaction folds it in).
pub fn is_summary(m: &Message) -> bool {
    m.role == "user"
        && m.content
            .as_deref()
            .is_some_and(|c| c.starts_with(SUMMARY_OPEN))
}

/// A tail may start at a user message or an assistant message; never at a
/// tool result (it would be separated from the call that produced it).
fn is_boundary(m: &Message) -> bool {
    m.role == "user" || m.role == "assistant"
}

/// Index where the verbatim tail starts: the earliest turn boundary such
/// that the tail stays within `keep_tokens`. Returns `conv.len()` (empty
/// tail) when even the last message is larger than that, and None when the
/// whole conversation after the head already fits — nothing to compact.
pub fn split_point(conv: &[Message], keep_tokens: u64) -> Option<usize> {
    let head = head_len(conv);
    let mut acc = 0u64;
    let mut cut = conv.len();
    for i in (head..conv.len()).rev() {
        acc += est_tokens(&conv[i]);
        if acc > keep_tokens {
            break;
        }
        if is_boundary(&conv[i]) {
            cut = i;
        }
    }
    // Something must be left to summarise (a lone old summary does not count).
    let summarisable = conv[head..cut]
        .iter()
        .any(|m| !is_memory_block(m) && !is_summary(m));
    summarisable.then_some(cut)
}

/// Estimated tokens that compaction at `cut` would summarise (excluding
/// memory blocks, which are dropped, and an earlier summary).
pub fn summarisable_tokens(conv: &[Message], cut: usize) -> u64 {
    conv[head_len(conv)..cut]
        .iter()
        .filter(|m| !is_memory_block(m) && !is_summary(m))
        .map(est_tokens)
        .sum()
}

/// Shorten `text` to about `max_chars`: the first ~60% and last ~40% of
/// the budget, cut at line ends, with a marker in between. Returns the text
/// and, when cut, (omitted lines, omitted chars, total lines).
pub fn cap_output(text: &str, max_chars: usize) -> (String, Option<(usize, usize, usize)>) {
    if max_chars == 0 || text.len() <= max_chars {
        return (text.to_string(), None);
    }
    let total_lines = text.lines().count();
    let head_budget = max_chars * 6 / 10;
    let tail_budget = max_chars - head_budget;
    // Head: whole lines while they fit (at least one line, cut if huge).
    let mut head_end = 0;
    for (i, _) in text.match_indices('\n') {
        if i + 1 > head_budget {
            break;
        }
        head_end = i + 1;
    }
    if head_end == 0 {
        head_end = floor_boundary(text, head_budget);
    }
    // Tail: whole lines from the end while they fit.
    let mut tail_start = text.len();
    for (i, _) in text
        .match_indices('\n')
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        if text.len() - (i + 1) > tail_budget || i < head_end {
            break;
        }
        tail_start = i + 1;
    }
    if tail_start == text.len() {
        tail_start = ceil_boundary(text, text.len() - tail_budget).max(head_end);
    }
    let omitted = &text[head_end..tail_start];
    let info = (omitted.lines().count(), omitted.len(), total_lines);
    (
        format!("{}{{MARKER}}{}", &text[..head_end], &text[tail_start..]),
        Some(info),
    )
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

pub const SUMMARY_OPEN: &str = "<compacted-context>";
pub const SUMMARY_CLOSE: &str = "</compacted-context>";

/// Instruction appended to the conversation to obtain the summary.
pub fn summary_prompt(focus: Option<&str>) -> String {
    let mut p = String::from(
        "STOP. Do not call any tools and do not continue the task. The conversation \
         is about to be compacted to free context space: everything above, except the \
         system prompt and the last few messages, will be replaced by what you write \
         now. Write a detailed summary that lets you continue the work seamlessly \
         without re-reading files or asking the user again. Use these sections:\n\n\
         1. Primary request and intent: what the user asked for, in detail; quote every \
         user instruction and correction that still applies.\n\
         2. Key technical facts: environment, commands, conventions, decisions made.\n\
         3. Files and code: every file read, created or modified, with its full path, \
         why it matters and what changed; include short code snippets where exact \
         text matters.\n\
         4. Errors and fixes: what failed, exact error text where useful, and how it \
         was resolved.\n\
         5. Done so far: completed steps and verified results.\n\
         6. Pending work: what remains, in order.\n\
         7. Current state: exactly what was being done right before this summary, \
         including any command whose result is still unknown.\n\
         8. Next step: the single next action, consistent with the user's latest \
         request.\n\n\
         Be specific: names, paths, numbers, commands. Do not invent anything. \
         Reply with the summary only, as plain text.",
    );
    if let Some(f) = focus.map(str::trim).filter(|f| !f.is_empty()) {
        p.push_str("\n\nAdditional instructions for this summary: ");
        p.push_str(f);
    }
    p
}

/// Remove reasoning (`<think>…</think>`, or everything up to a lone
/// `</think>`) and surrounding whitespace from the model's summary.
pub fn clean_summary(text: &str) -> String {
    let mut t = text;
    if let Some(i) = t.rfind("</think>") {
        t = &t[i + "</think>".len()..];
    }
    t.trim().to_string()
}

fn user(content: String) -> Message {
    Message {
        role: "user".into(),
        content: Some(content),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }
}

/// Messages for the summary request: the conversation as is + instruction.
pub fn summary_request(conv: &[Message], focus: Option<&str>) -> Vec<Message> {
    let mut msgs = conv.to_vec();
    msgs.push(user(summary_prompt(focus)));
    msgs
}

/// Build the compacted conversation. `extra` is appended inside the summary
/// message (e.g. the current todo list, which lives outside the history).
pub fn compacted(conv: &[Message], cut: usize, summary: &str, extra: Option<&str>) -> Vec<Message> {
    let head = head_len(conv);
    let mut out: Vec<Message> = conv[..head].to_vec();
    let mut text = format!(
        "{SUMMARY_OPEN}\nThis session continues an earlier conversation that was compacted to \
         save context. Summary of everything before the most recent messages:\n\n{summary}\n"
    );
    if let Some(e) = extra.filter(|e| !e.trim().is_empty()) {
        text.push('\n');
        text.push_str(e.trim());
        text.push('\n');
    }
    text.push_str(&format!(
        "{SUMMARY_CLOSE}\nThe most recent messages follow verbatim. Continue from where \
         the work left off; do not ask the user to repeat anything."
    ));
    out.push(user(text));
    out.extend(conv[cut..].iter().cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::{FunctionCall, ToolCall};

    fn msg(role: &str, text: &str) -> Message {
        Message {
            role: role.into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    fn call(args: &str) -> Message {
        Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: "c1".into(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "shell".into(),
                    arguments: args.into(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    fn tool(text: &str) -> Message {
        Message {
            role: "tool".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: Some("c1".into()),
            reasoning_content: None,
        }
    }

    fn words(n: usize) -> String {
        "word ".repeat(n) // 5 chars each -> ~1.25 tokens
    }

    #[test]
    fn head_is_leading_system_only() {
        let c = vec![
            msg("system", "s"),
            msg("system", "rules"),
            msg("user", "u"),
            msg("system", "<memory>x"),
        ];
        assert_eq!(head_len(&c), 2);
        assert!(is_memory_block(&c[3]));
        assert!(!is_memory_block(&c[0]));
    }

    #[test]
    fn nothing_to_compact_when_all_fits() {
        let c = vec![
            msg("system", "s"),
            msg("user", "hi"),
            msg("assistant", "hello"),
        ];
        assert_eq!(split_point(&c, 1000), None);
    }

    #[test]
    fn tail_never_starts_at_tool_result() {
        // old turn | assistant call + tool result (recent)
        let c = vec![
            msg("system", "s"),
            msg("user", &words(400)),
            msg("assistant", &words(400)),
            call("ls"),
            tool(&words(40)),
        ];
        // Budget covers the tool result only: cutting there would orphan it,
        // so the tail must include the call too, or be empty.
        let cut = split_point(&c, 30).unwrap();
        assert_ne!(c.get(cut).map(|m| m.role.as_str()), Some("tool"));
        let cut = split_point(&c, 120).unwrap();
        assert_eq!(cut, 3, "call + result kept together");
    }

    #[test]
    fn huge_last_message_gives_empty_tail() {
        let c = vec![
            msg("system", "s"),
            msg("user", "task"),
            call("cat big"),
            tool(&words(10_000)),
        ];
        assert_eq!(split_point(&c, 1000), Some(4));
    }

    #[test]
    fn old_summary_alone_is_not_worth_compacting() {
        let c = vec![
            msg("system", "s"),
            msg("user", &format!("{SUMMARY_OPEN} old {SUMMARY_CLOSE}")),
            msg("system", "<memory>m"),
            msg("user", &words(4000)),
        ];
        // The recent message fits the budget; before it only an old summary
        // and a memory block remain, so compaction would gain nothing.
        assert_eq!(split_point(&c, 6000), None); // message is ~5000 tokens
        // With a small budget the big message itself gets summarised.
        assert_eq!(split_point(&c, 10), Some(4));
    }

    #[test]
    fn compacted_shape() {
        let c = vec![
            msg("system", "sys"),
            msg("user", "task"),
            msg("assistant", "a1"),
            msg("system", "<memory>m"),
            msg("user", "next"),
            call("ls"),
            tool("out"),
        ];
        let out = compacted(&c, 4, "SUMMARY TEXT", Some("Todo:\n- [ ] x"));
        assert_eq!(out.len(), 1 + 1 + 3);
        assert_eq!(out[0].content.as_deref(), Some("sys"));
        let s = out[1].content.as_deref().unwrap();
        assert!(is_summary(&out[1]));
        assert!(s.contains("SUMMARY TEXT") && s.contains("- [ ] x"));
        assert_eq!(out[2].content.as_deref(), Some("next"));
        assert_eq!(out[4].role, "tool");
        // A second compaction folds the previous summary in.
        assert!(split_point(&out, 0).is_some());
    }

    #[test]
    fn summary_request_appends_instruction_only() {
        let c = vec![msg("system", "sys"), msg("user", "task")];
        let r = summary_request(&c, Some("focus on the parser"));
        assert_eq!(r.len(), 3);
        assert_eq!(
            r[..2].iter().map(|m| m.content.clone()).collect::<Vec<_>>(),
            c.iter().map(|m| m.content.clone()).collect::<Vec<_>>()
        );
        assert!(
            r[2].content
                .as_deref()
                .unwrap()
                .ends_with("focus on the parser")
        );
    }

    #[test]
    fn token_estimate_counts_digits() {
        assert_eq!(est_text_tokens("1234567890"), 10);
        assert_eq!(est_text_tokens("abcdefg"), 2);
        let seq: String = (1..=1000).map(|i| format!("{i}\n")).collect();
        let budget = char_budget(&seq, 1000);
        assert!(budget < 1300, "digits: ~1 byte per token, got {budget}");
        let prose = "the quick brown fox jumps over the lazy dog ".repeat(50);
        assert!(char_budget(&prose, 1000) > 3000);
    }

    #[test]
    fn cap_output_keeps_head_and_tail_lines() {
        let text: String = (1..=10_000).map(|i| format!("line {i}\n")).collect();
        let (out, info) = cap_output(&text, 2000);
        let (omitted_lines, omitted_chars, total) = info.unwrap();
        assert_eq!(total, 10_000);
        assert!(out.starts_with("line 1\nline 2\n"));
        assert!(out.ends_with("line 10000\n"));
        assert!(out.contains("{MARKER}"));
        assert!(out.len() < 2100);
        let kept = out.replace("{MARKER}", "");
        assert_eq!(kept.len() + omitted_chars, text.len());
        assert_eq!(kept.lines().count() + omitted_lines, total);
    }

    #[test]
    fn cap_output_small_or_disabled_is_unchanged() {
        assert_eq!(cap_output("short", 100), ("short".to_string(), None));
        let big = "x".repeat(500);
        assert_eq!(cap_output(&big, 0).1, None);
    }

    #[test]
    fn cap_output_single_huge_line_is_cut_safely() {
        let text = "é".repeat(5000); // 2-byte chars, no newlines
        let (out, info) = cap_output(&text, 1000);
        assert!(info.is_some());
        assert!(out.len() <= 1000 + "{MARKER}".len());
    }

    #[test]
    fn clean_summary_strips_reasoning() {
        assert_eq!(
            clean_summary("<think>hmm</think>\n\nThe summary."),
            "The summary."
        );
        assert_eq!(clean_summary("reasoning only closed</think>Text"), "Text");
        assert_eq!(clean_summary("  plain  "), "plain");
    }
}
