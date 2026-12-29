//! A turn that cannot end. A turn ends only with a reply that has no tool
//! call; a model that believes every reply needs one writes its summary,
//! adds `echo "turn ended"` and is asked for another reply, again and again.
//! Such replies are told apart here: their tool calls do nothing (a bare
//! `echo`, `printf`, `true` or `:`), or their text says again what an
//! earlier reply of the same turn said. After [`WARN_AT`] of them in a row
//! the tool result says how a turn ends; after [`STOP_AT`] chatus ends it.
//!
//! Everything is read from the conversation: the turn is what follows its
//! last user message (a scheduled message, an event or a steer that arrives
//! meanwhile starts the count again).

use crate::api::types::{Message, ToolCall};
use std::collections::HashSet;

/// Replies in a row that went nowhere before the tool result says so.
pub const WARN_AT: usize = 2;
/// ... and before chatus ends the turn itself.
pub const STOP_AT: usize = 4;
/// At most this many of the turn's latest replies are compared.
const LOOK_BACK: usize = 40;
/// Shorter texts are not compared (a "Done." may well come twice).
const MIN_WORDS: usize = 8;
/// Share of words two replies have in common to count as the same.
const SAME: f64 = 0.8;

/// What to do once the tool results of a reply are all in.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Go,
    /// Send the results with [`warning`] added to the last one.
    Warn(usize),
    /// End the turn instead of asking for another reply.
    Stop(usize),
}

pub fn verdict(conversation: &[Message]) -> Verdict {
    match run(conversation) {
        n if n >= STOP_AT => Verdict::Stop(n),
        n if n >= WARN_AT => Verdict::Warn(n),
        _ => Verdict::Go,
    }
}

/// The note added to the last tool result after `n` such replies.
pub fn warning(n: usize) -> String {
    format!(
        "[chatus: {n} replies in a row only ran echo or said again what an earlier reply of \
         this turn said. A tool call never ends a turn: every one, echo included, is answered \
         with its result and another reply is asked for. If this turn's work is done, reply \
         with text and no tool call: that ends the turn. After {STOP_AT} such replies in a row \
         chatus ends the turn itself.]"
    )
}

/// The replies in a row, at the end of the turn in progress, that called
/// tools to no purpose.
pub fn run(conversation: &[Message]) -> usize {
    let start = conversation
        .iter()
        .rposition(|m| m.role == "user")
        .map_or(0, |i| i + 1);
    let replies: Vec<&Message> = conversation[start..]
        .iter()
        .filter(|m| m.role == "assistant")
        .collect();
    let replies = &replies[replies.len().saturating_sub(LOOK_BACK)..];
    let words: Vec<HashSet<String>> = replies
        .iter()
        .map(|m| words(m.content.as_deref().unwrap_or("")))
        .collect();
    let idle = |i: usize| {
        let Some(calls) = replies[i].tool_calls.as_deref().filter(|c| !c.is_empty()) else {
            return false;
        };
        calls.iter().all(does_nothing)
            || (words[i].len() >= MIN_WORDS && words[..i].iter().any(|w| same(&words[i], w)))
    };
    (0..replies.len()).rev().take_while(|&i| idle(i)).count()
}

/// A shell call that only prints what it was given.
fn does_nothing(call: &ToolCall) -> bool {
    if call.function.name != "shell" {
        return false;
    }
    let Ok(args) = serde_json::from_str::<serde_json::Value>(&call.function.arguments) else {
        return false;
    };
    let Some(cmd) = args.get("command").and_then(|c| c.as_str()) else {
        return false;
    };
    let cmd = cmd.trim();
    if cmd.contains(['>', '<', '|', ';', '&', '`', '\n']) || cmd.contains("$(") {
        return false;
    }
    matches!(
        cmd.split_whitespace().next(),
        None | Some("echo" | "printf" | "true" | ":")
    )
}

fn words(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 1)
        .map(str::to_lowercase)
        .collect()
}

fn same(a: &HashSet<String>, b: &HashSet<String>) -> bool {
    if b.len() < MIN_WORDS {
        return false;
    }
    let common = a.intersection(b).count() as f64;
    let all = a.union(b).count() as f64;
    common / all >= SAME
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::FunctionCall;

    fn msg(role: &str, content: &str) -> Message {
        Message {
            role: role.into(),
            content: (!content.is_empty()).then(|| content.to_string()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    fn reply(text: &str, calls: &[(&str, &str)]) -> Message {
        let mut m = msg("assistant", text);
        m.tool_calls = Some(
            calls
                .iter()
                .enumerate()
                .map(|(i, (name, args))| ToolCall {
                    id: format!("c{i}"),
                    call_type: "function".into(),
                    function: FunctionCall {
                        name: (*name).into(),
                        arguments: (*args).into(),
                    },
                })
                .collect(),
        );
        m
    }

    fn echo(what: &str) -> (&'static str, String) {
        (
            "shell",
            format!(r#"{{"command":"echo \"{what}\"","timeout_secs":5}}"#),
        )
    }

    fn turn(replies: Vec<Message>) -> Vec<Message> {
        let mut c = vec![msg("user", "[Continuous operation \"x\" · cycle 1862]")];
        for r in replies {
            let has_calls = r.tool_calls.is_some();
            c.push(r);
            if has_calls {
                c.push(msg("tool", "ok"));
            }
        }
        c
    }

    const SUMMARY: &str = "Cycle 1862 is complete and logged — the AAVE rotation watch fired in \
                           the fade direction, doubly killing the rotation thesis. No action — \
                           flat. The turn is ended; the next cycle follows.";

    #[test]
    fn echo_to_end_the_turn_is_counted_then_warned_then_stopped() {
        let (n, a) = echo("turn closed - c1862");
        let work = reply(
            "AAVE fired.",
            &[(
                "shell",
                r#"{"command":"cd /x && echo \"- c1862 AAVE\" >> journal.md && echo \"turn closed\""}"#,
            )],
        );
        let mut replies = vec![work, reply("", &[(n, &a)])];
        assert_eq!(
            verdict(&turn(replies.clone())),
            Verdict::Go,
            "the work is not counted"
        );
        let (n, a) = echo("turn ended - c1862");
        replies.push(reply("", &[(n, &a)]));
        assert_eq!(verdict(&turn(replies.clone())), Verdict::Warn(2));
        let (n, a) = echo("end");
        replies.push(reply(SUMMARY, &[(n, &a)]));
        replies.push(reply(SUMMARY, &[("todo", r#"{"items":["x"]}"#)]));
        assert_eq!(verdict(&turn(replies)), Verdict::Stop(4));
    }

    #[test]
    fn the_same_summary_again_counts_even_with_a_real_tool() {
        let book = ("revolutx_get_book", r#"{"symbol":"BTC/USD"}"#);
        let first = reply(SUMMARY, &[book]);
        let again = reply(&SUMMARY.replace("doubly", "twice over,"), &[book]);
        assert_eq!(run(&turn(vec![first.clone()])), 0);
        assert_eq!(run(&turn(vec![first, again.clone(), again])), 2);
    }

    #[test]
    fn different_work_and_a_new_message_start_the_count_again() {
        let (n, a) = echo("end");
        let mut c = turn(vec![reply("", &[(n, &a)]), reply("", &[(n, &a)])]);
        assert_eq!(run(&c), 2);
        c.push(reply(
            "Placing the bid now that the level held.",
            &[("place_order", "{}")],
        ));
        c.push(msg("tool", "ok"));
        assert_eq!(run(&c), 0);
        c.push(reply("", &[(n, &a)]));
        c.push(msg("tool", "end"));
        assert_eq!(run(&c), 1);
        c.push(msg("user", "[Scheduled message]"));
        assert_eq!(run(&c), 0);
    }

    #[test]
    fn only_bare_prints_do_nothing() {
        let call = |cmd: &str| ToolCall {
            id: "c".into(),
            call_type: "function".into(),
            function: FunctionCall {
                name: "shell".into(),
                arguments: serde_json::json!({ "command": cmd }).to_string(),
            },
        };
        for cmd in ["echo done", "printf 'ok\\n'", "true", ":", "  echo  "] {
            assert!(does_nothing(&call(cmd)), "{cmd}");
        }
        for cmd in [
            "echo x >> log.md",
            "echo x | tee f",
            "echo $(date)",
            "echo a && rm b",
            "date",
            "ls",
        ] {
            assert!(!does_nothing(&call(cmd)), "{cmd}");
        }
    }
}
