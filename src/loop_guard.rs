//! Noticing a model whose thinking goes in circles, while it streams.
//!
//! Two kinds, from long-running chats:
//!
//! - **Repeating**: the model means to act but only says so, over and over
//!   ("OK." / "Let me do it." / "I'll call the shell tool."), for up to
//!   100k characters. Its lines, split at line and sentence ends and
//!   compared without case or punctuation, are counted over the last
//!   [`WINDOW`]: at most [`DISTINCT`] different ones is a loop. Models
//!   sometimes stutter like that for a few hundred characters and go on by
//!   themselves, so it counts only once it has lasted [`SUSTAIN`] characters.
//!   Over 535 saved replies this found the four runaway loops (cut at 20k to
//!   70k characters instead of 60k to 150k) and nothing else.
//! - **Too long**: deliberation that keeps coming back to the same points
//!   in new words reads like any long reasoning, so only its length tells:
//!   more than `[thinking] max_chars` in one reply.

use std::collections::VecDeque;

/// Lines compared.
pub const WINDOW: usize = 40;
/// At most this many different lines among the last WINDOW: a loop.
pub const DISTINCT: usize = 20;
/// Characters a loop must go on for before it counts.
pub const SUSTAIN: usize = 2_000;
/// A line longer than this without an end is taken as one.
const LONGEST_LINE: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The different lines of the loop, in the order they came, and how
    /// many lines it repeated.
    Repeating { lines: Vec<String>, count: usize },
    /// Thinking passed `max_chars`.
    TooLong,
}

#[derive(Debug, Default, Clone)]
pub struct LoopGuard {
    /// Characters of thinking seen in this reply.
    pub chars: usize,
    max_chars: usize,
    /// Look for repeating lines (`[thinking] loop_guard`).
    repeats: bool,
    /// The last few thousand characters.
    recent: String,
    /// Text since the last line end.
    pending: String,
    /// The last WINDOW lines: (compared form, as written).
    window: VecDeque<(String, String)>,
    /// `chars` when the window first looked like a loop, while it still does.
    looping_since: Option<usize>,
    /// Lines in the loop so far.
    looped: usize,
    /// Verdict given: nothing more until reset.
    tripped: bool,
}

impl LoopGuard {
    /// `max_chars`: 0 = no length limit. `repeats`: look for loops.
    pub fn new(max_chars: usize, repeats: bool) -> Self {
        Self {
            max_chars,
            repeats,
            ..Default::default()
        }
    }

    /// How the thinking ended, about `max` bytes from a line start.
    pub fn ending(&self, max: usize) -> &str {
        tail(&self.recent, max)
    }

    /// More thinking. Some(verdict) once, when the reply should be cut.
    pub fn feed(&mut self, text: &str) -> Option<Verdict> {
        if self.tripped || text.is_empty() {
            return None;
        }
        self.chars += text.len();
        self.recent.push_str(text);
        if self.recent.len() > 8_000 {
            let mut cut = self.recent.len() - 4_000;
            while !self.recent.is_char_boundary(cut) {
                cut += 1;
            }
            self.recent.drain(..cut);
        }
        if !self.repeats {
            if self.max_chars > 0 && self.chars > self.max_chars {
                self.tripped = true;
                return Some(Verdict::TooLong);
            }
            return None;
        }
        self.pending.push_str(text);
        let mut verdict = None;
        while let Some(end) = line_end(&self.pending) {
            let line: String = self.pending.drain(..end).collect();
            verdict = verdict.or_else(|| self.line(&line));
        }
        if self.pending.len() > LONGEST_LINE {
            let line = std::mem::take(&mut self.pending);
            verdict = verdict.or_else(|| self.line(&line));
        }
        if verdict.is_none() && self.max_chars > 0 && self.chars > self.max_chars {
            verdict = Some(Verdict::TooLong);
        }
        self.tripped = verdict.is_some();
        verdict
    }

    fn line(&mut self, line: &str) -> Option<Verdict> {
        let key = compared(line);
        // "1." of a list, a code fence: no words, nothing to compare.
        if !key.bytes().any(|b| b.is_ascii_alphabetic()) {
            return None;
        }
        self.window.push_back((key, line.trim().to_string()));
        if self.window.len() > WINDOW {
            self.window.pop_front();
        }
        let mut seen: Vec<&str> = Vec::new();
        for (k, _) in &self.window {
            if !seen.contains(&k.as_str()) {
                seen.push(k);
            }
        }
        if self.window.len() < WINDOW || seen.len() > DISTINCT {
            self.looping_since = None;
            self.looped = 0;
            return None;
        }
        let since = *self.looping_since.get_or_insert(self.chars);
        self.looped += 1;
        if self.chars - since < SUSTAIN {
            return None;
        }
        let mut lines: Vec<String> = Vec::new();
        let mut keys: Vec<&str> = Vec::new();
        for (k, l) in &self.window {
            if !keys.contains(&k.as_str()) {
                keys.push(k);
                lines.push(l.clone());
            }
        }
        Some(Verdict::Repeating {
            lines,
            count: self.looped + WINDOW,
        })
    }
}

/// Where the first line ends in `s` (after its end mark), if it does yet:
/// a newline, or `.`, `!` or `?` followed by white space.
fn line_end(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    for (i, &c) in b.iter().enumerate() {
        if c == b'\n' {
            return Some(i + 1);
        }
        if matches!(c, b'.' | b'!' | b'?') && b.get(i + 1).is_some_and(|n| n.is_ascii_whitespace())
        {
            return Some(i + 1);
        }
    }
    None
}

/// Lower case words, single spaces: "I'll call it." = "ill call it".
fn compared(line: &str) -> String {
    let mut out = String::new();
    for word in line
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .map(|w| w.replace('\'', ""))
        .filter(|w| !w.is_empty())
    {
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(word.chars().flat_map(char::to_lowercase));
    }
    out
}

/// What the model is told when its thinking was cut, and the line shown.
pub fn nudge(verdict: &Verdict, chars: usize, tail: &str) -> (String, String) {
    match verdict {
        Verdict::Repeating { lines, count } => {
            let mut quoted = String::new();
            for l in lines {
                if quoted.len() > 800 {
                    quoted.push_str(" …");
                    break;
                }
                quoted.push_str(&format!(" «{l}»"));
            }
            (
                format!(
                    "[chatus] Your reasoning was cut off after {chars} characters: it was \
                     going in circles, repeating these lines:{quoted}\n\
                     Do not deliberate again. If you meant to call a tool, call it now, as a \
                     tool call; otherwise give your answer. Keep your reasoning short."
                ),
                format!(
                    "Thinking went in circles ({count} lines over and over); cut off after \
                     {chars} characters and asked to act."
                ),
            )
        }
        Verdict::TooLong => (
            format!(
                "[chatus] Your reasoning was cut off after {chars} characters, past the \
                 limit. It ended with:\n«{tail}»\n\
                 Decide with what you have: make the tool call or give your answer now, \
                 with brief reasoning."
            ),
            format!("Thinking ran past {chars} characters; cut off and asked to act."),
        ),
    }
}

/// The last `max` bytes of `s`, from a line start when there is one.
pub fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s.trim();
    }
    let mut cut = s.len() - max;
    while !s.is_char_boundary(cut) {
        cut += 1;
    }
    let t = &s[cut..];
    t.find('\n').map_or(t, |i| &t[i + 1..]).trim()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fed in pieces, as a stream comes.
    fn run(g: &mut LoopGuard, text: &str) -> Option<(usize, Verdict)> {
        let b = text.as_bytes();
        let mut at = 0;
        while at < b.len() {
            let mut end = (at + 7).min(b.len());
            while !text.is_char_boundary(end) {
                end += 1;
            }
            if let Some(v) = g.feed(&text[at..end]) {
                return Some((end, v));
            }
            at = end;
        }
        None
    }

    const STUTTER: &str = "OK.\n\nLet me do it.\n\nI'll call the shell tool.\n\nExecuting.\n\n\
                           Let me call it.\n\nOK.\n\nI'll call the shell tool now.\n\nCalling.\n\n";

    fn reasoning(n: usize) -> String {
        (0..n)
            .map(|i| {
                format!(
                    "Step {i}: the spread at level {i} is {} bps, so consider fee tier {}.\n",
                    i * 3,
                    i % 7
                )
            })
            .collect()
    }

    #[test]
    fn a_runaway_stutter_is_cut_once_it_lasts() {
        let mut g = LoopGuard::new(0, true);
        let text = format!("{}{}", reasoning(30), STUTTER.repeat(100));
        let (at, v) = run(&mut g, &text).expect("a loop");
        let Verdict::Repeating { lines, count } = v else {
            panic!("{v:?}")
        };
        let start = reasoning(30).len();
        assert!(at > start + SUSTAIN, "not at once: {at}");
        assert!(at < start + SUSTAIN + 3 * WINDOW * 20, "soon after: {at}");
        assert!(
            lines.contains(&"I'll call the shell tool.".to_string()),
            "{lines:?}"
        );
        assert!(lines.len() <= DISTINCT && count >= WINDOW);
        // Once only.
        assert_eq!(g.feed(STUTTER), None);
    }

    #[test]
    fn a_short_stutter_and_ordinary_reasoning_are_left_alone() {
        let mut g = LoopGuard::new(0, true);
        // ~800 characters of stutter, then on with the work.
        let text = format!("{}{}{}", reasoning(40), STUTTER.repeat(6), reasoning(400));
        assert_eq!(run(&mut g, &text), None);
        // Lists and code: lines without words do not count.
        let mut g = LoopGuard::new(0, true);
        let listy = "1.\n2.\n3.\n```\n}\n```\n".repeat(500);
        assert_eq!(run(&mut g, &listy), None);
    }

    #[test]
    fn the_real_loops_are_found() {
        // The end of a reply from a running chat (lightly shortened).
        let real = "Let me do it in one command.\n\nOK, executing.\n\nLet me run the command.\n\n\
            I'll check the available hours and sample a trade line.\n\nOK, doing it.\n\n\
            Let me call the shell tool.\n\n";
        let loop_part = "I'll call the shell tool.\n\nOK.\n\nLet me do it.\n\nCalling now.\n\n\
            I'll check the trade tape format.\n\nOK.\n\nExecuting.\n\nLet me call it.\n\n\
            OK.\n\nI'll call the shell tool now.\n\nLet me do it.\n\nOK.\n\nCalling the shell tool.\n\n";
        let mut g = LoopGuard::new(0, true);
        let text = format!("{}{real}{}", reasoning(50), loop_part.repeat(40));
        assert!(matches!(
            run(&mut g, &text),
            Some((_, Verdict::Repeating { .. }))
        ));

        // The same cycle word for word: "read_file x" among the lines.
        let exact = "Making the tool call.\n\nLet me read the file.\n\nOK.\n\nHere it is.\n\n\
            I'm making the call.\n\nread_file results/test_patient_xrp.py\n\nOK.\n\n\
            Making the call.\n\nLet me do it.\n\nHere.\n\n";
        let mut g = LoopGuard::new(0, true);
        let Some((_, Verdict::Repeating { lines, .. })) = run(&mut g, &exact.repeat(60)) else {
            panic!()
        };
        assert!(
            lines.iter().any(|l| l.starts_with("read_file")),
            "{lines:?}"
        );
    }

    #[test]
    fn too_long_thinking_is_cut_at_the_limit() {
        let mut g = LoopGuard::new(5_000, true);
        let (at, v) = run(&mut g, &reasoning(400)).expect("cut");
        assert_eq!(v, Verdict::TooLong);
        assert!((5_000..5_010).contains(&at), "{at}");
        let mut g = LoopGuard::new(0, true);
        assert_eq!(run(&mut g, &reasoning(400)), None);
        // With loop_guard off only the length counts.
        let mut g = LoopGuard::new(0, false);
        assert_eq!(run(&mut g, &STUTTER.repeat(100)), None);
        let mut g = LoopGuard::new(5_000, false);
        let text = STUTTER.repeat(100);
        let (at, v) = run(&mut g, &text).unwrap();
        assert_eq!(v, Verdict::TooLong);
        let end = g.ending(200);
        assert!(!end.is_empty() && end.len() <= 200);
        assert!(text[..at].trim_end().ends_with(end), "{end:?}");
    }

    #[test]
    fn lines_split_across_pieces_and_without_an_end() {
        assert_eq!(line_end("OK. next"), Some(3));
        assert_eq!(line_end("v0.7885 then"), None);
        assert_eq!(line_end("a\nb"), Some(2));
        assert_eq!(
            compared("I'll call the SHELL tool."),
            "ill call the shell tool"
        );
        // A huge line with no end is still taken.
        let mut g = LoopGuard::new(0, true);
        g.feed(&"x".repeat(LONGEST_LINE + 10));
        assert!(g.pending.is_empty());
        assert_eq!(g.window.len(), 1);
    }

    #[test]
    fn the_nudge_names_the_loop_and_the_tail_starts_at_a_line() {
        let v = Verdict::Repeating {
            lines: vec!["OK.".into(), "I'll call the shell tool.".into()],
            count: 60,
        };
        let (sent, shown) = nudge(&v, 23_000, "");
        assert!(sent.contains("«I'll call the shell tool.»") && sent.contains("call it now"));
        assert!(shown.contains("60 lines") && shown.contains("23000"));
        assert_eq!(tail("first\nsecond\nthird", 12), "third");
        assert_eq!(tail("short", 100), "short");
        let (sent, _) = nudge(&Verdict::TooLong, 50_001, "the market is quiet");
        assert!(sent.contains("«the market is quiet»"));
    }
}
