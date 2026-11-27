//! Cursor editing for the prompt line (readline/emacs-style keys).
//!
//! The cursor is a byte offset into the buffer, always kept on a char
//! boundary. Code elsewhere may replace the buffer directly, so every
//! operation clamps the cursor first instead of trusting it.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditOp {
    Insert(char),
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
    Backspace,
    Delete,
    /// Ctrl+W / Alt+Backspace: delete the word before the cursor.
    DeleteWordBack,
    /// Alt+D: delete the word after the cursor.
    DeleteWordForward,
    /// Ctrl+U: delete from line start to cursor.
    KillToStart,
    /// Ctrl+K: delete from cursor to line end.
    KillToEnd,
}

/// Map a key to an edit operation. Returns None for keys that are not line
/// edits (Enter, Esc, arrows Up/Down, ...) and for unbound Ctrl/Alt chords,
/// which must not be typed in as plain letters.
pub fn op_for_key(key: &KeyEvent) -> Option<EditOp> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    Some(match key.code {
        KeyCode::Left if ctrl || alt => EditOp::WordLeft,
        KeyCode::Right if ctrl || alt => EditOp::WordRight,
        KeyCode::Left => EditOp::Left,
        KeyCode::Right => EditOp::Right,
        KeyCode::Home => EditOp::Home,
        KeyCode::End => EditOp::End,
        KeyCode::Backspace if ctrl || alt => EditOp::DeleteWordBack,
        KeyCode::Backspace => EditOp::Backspace,
        KeyCode::Delete => EditOp::Delete,
        KeyCode::Char(c) if ctrl => match c.to_ascii_lowercase() {
            'a' => EditOp::Home,
            'e' => EditOp::End,
            'b' => EditOp::Left,
            'f' => EditOp::Right,
            'd' => EditOp::Delete,
            'h' => EditOp::Backspace,
            'w' => EditOp::DeleteWordBack,
            'u' => EditOp::KillToStart,
            'k' => EditOp::KillToEnd,
            _ => return None,
        },
        KeyCode::Char(c) if alt => match c.to_ascii_lowercase() {
            'b' => EditOp::WordLeft,
            'f' => EditOp::WordRight,
            'd' => EditOp::DeleteWordForward,
            _ => return None,
        },
        KeyCode::Char(c) => EditOp::Insert(c),
        _ => return None,
    })
}

/// Largest char boundary <= `cursor`, capped at the buffer length.
pub fn clamp(buf: &str, cursor: usize) -> usize {
    let mut c = cursor.min(buf.len());
    while !buf.is_char_boundary(c) {
        c -= 1;
    }
    c
}

fn prev_char(buf: &str, c: usize) -> usize {
    buf[..c].char_indices().next_back().map_or(0, |(i, _)| i)
}

fn next_char(buf: &str, c: usize) -> usize {
    buf[c..].chars().next().map_or(c, |ch| c + ch.len_utf8())
}

/// Start of the word before `c`: skip whitespace, then non-whitespace.
fn word_start(buf: &str, c: usize) -> usize {
    let mut i = c;
    let mut seen_word = false;
    for (idx, ch) in buf[..c].char_indices().rev() {
        if ch.is_whitespace() {
            if seen_word {
                break;
            }
        } else {
            seen_word = true;
        }
        i = idx;
    }
    i
}

/// End of the word after `c`: skip whitespace, then non-whitespace.
fn word_end(buf: &str, c: usize) -> usize {
    let mut seen_word = false;
    for (idx, ch) in buf[c..].char_indices() {
        if ch.is_whitespace() {
            if seen_word {
                return c + idx;
            }
        } else {
            seen_word = true;
        }
    }
    buf.len()
}

pub fn apply(buf: &mut String, cursor: &mut usize, op: EditOp) {
    let c = clamp(buf, *cursor);
    *cursor = match op {
        EditOp::Insert(ch) => {
            buf.insert(c, ch);
            c + ch.len_utf8()
        }
        EditOp::Left => prev_char(buf, c),
        EditOp::Right => next_char(buf, c),
        EditOp::WordLeft => word_start(buf, c),
        EditOp::WordRight => word_end(buf, c),
        EditOp::Home => 0,
        EditOp::End => buf.len(),
        EditOp::Backspace => {
            let p = prev_char(buf, c);
            buf.replace_range(p..c, "");
            p
        }
        EditOp::Delete => {
            let n = next_char(buf, c);
            buf.replace_range(c..n, "");
            c
        }
        EditOp::DeleteWordBack => {
            let p = word_start(buf, c);
            buf.replace_range(p..c, "");
            p
        }
        EditOp::DeleteWordForward => {
            let n = word_end(buf, c);
            buf.replace_range(c..n, "");
            c
        }
        EditOp::KillToStart => {
            buf.replace_range(..c, "");
            0
        }
        EditOp::KillToEnd => {
            buf.truncate(c);
            c
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run ops on `text` with the cursor at `at`; return (text, cursor).
    fn run(text: &str, at: usize, ops: &[EditOp]) -> (String, usize) {
        let mut b = text.to_string();
        let mut c = at;
        for op in ops {
            apply(&mut b, &mut c, *op);
        }
        (b, c)
    }

    #[test]
    fn insert_in_middle() {
        assert_eq!(run("helo", 3, &[EditOp::Insert('l')]), ("hello".into(), 4));
    }

    #[test]
    fn left_right_stop_at_edges() {
        assert_eq!(run("ab", 0, &[EditOp::Left]).1, 0);
        assert_eq!(run("ab", 2, &[EditOp::Right]).1, 2);
        assert_eq!(
            run("ab", 2, &[EditOp::Left, EditOp::Left, EditOp::Left]).1,
            0
        );
    }

    #[test]
    fn multibyte_chars_move_and_delete_whole() {
        // "αβγ": each char is 2 bytes.
        assert_eq!(run("αβγ", 6, &[EditOp::Left]).1, 4);
        assert_eq!(run("αβγ", 4, &[EditOp::Backspace]), ("αγ".into(), 2));
        assert_eq!(run("αβγ", 2, &[EditOp::Delete]), ("αγ".into(), 2));
        assert_eq!(run("αγ", 2, &[EditOp::Insert('β')]), ("αβγ".into(), 4));
    }

    #[test]
    fn stale_cursor_is_clamped() {
        // Buffer replaced behind the editor's back; cursor past the end or
        // inside a multibyte char must not panic.
        assert_eq!(run("ab", 99, &[EditOp::Insert('c')]), ("abc".into(), 3));
        assert_eq!(run("αβ", 1, &[EditOp::Insert('x')]), ("xαβ".into(), 1));
    }

    #[test]
    fn backspace_and_delete_at_edges_are_noops() {
        assert_eq!(run("ab", 0, &[EditOp::Backspace]), ("ab".into(), 0));
        assert_eq!(run("ab", 2, &[EditOp::Delete]), ("ab".into(), 2));
    }

    #[test]
    fn word_moves() {
        let t = "foo  bar baz";
        assert_eq!(run(t, t.len(), &[EditOp::WordLeft]).1, 9);
        assert_eq!(run(t, 9, &[EditOp::WordLeft]).1, 5);
        assert_eq!(run(t, 5, &[EditOp::WordLeft]).1, 0);
        assert_eq!(run(t, 0, &[EditOp::WordRight]).1, 3);
        assert_eq!(run(t, 3, &[EditOp::WordRight]).1, 8);
        assert_eq!(run(t, 8, &[EditOp::WordRight]).1, t.len());
    }

    #[test]
    fn word_deletes() {
        assert_eq!(
            run("git commit -m", 13, &[EditOp::DeleteWordBack]),
            ("git commit ".into(), 11)
        );
        assert_eq!(
            run("git commit ", 11, &[EditOp::DeleteWordBack]),
            ("git ".into(), 4)
        );
        assert_eq!(
            run("git commit -m", 3, &[EditOp::DeleteWordForward]),
            ("git -m".into(), 3)
        );
    }

    #[test]
    fn kills() {
        assert_eq!(
            run("hello world", 6, &[EditOp::KillToStart]),
            ("world".into(), 0)
        );
        assert_eq!(
            run("hello world", 5, &[EditOp::KillToEnd]),
            ("hello".into(), 5)
        );
    }

    #[test]
    fn key_mapping() {
        let k = |code, m| op_for_key(&KeyEvent::new(code, m));
        assert_eq!(
            k(KeyCode::Char('x'), KeyModifiers::NONE),
            Some(EditOp::Insert('x'))
        );
        assert_eq!(
            k(KeyCode::Char('X'), KeyModifiers::SHIFT),
            Some(EditOp::Insert('X'))
        );
        assert_eq!(
            k(KeyCode::Char('a'), KeyModifiers::CONTROL),
            Some(EditOp::Home)
        );
        assert_eq!(
            k(KeyCode::Char('u'), KeyModifiers::CONTROL),
            Some(EditOp::KillToStart)
        );
        assert_eq!(
            k(KeyCode::Left, KeyModifiers::CONTROL),
            Some(EditOp::WordLeft)
        );
        assert_eq!(
            k(KeyCode::Char('b'), KeyModifiers::ALT),
            Some(EditOp::WordLeft)
        );
        // Unbound chords are swallowed, not typed as letters.
        assert_eq!(k(KeyCode::Char('z'), KeyModifiers::CONTROL), None);
        assert_eq!(k(KeyCode::Up, KeyModifiers::NONE), None);
        assert_eq!(k(KeyCode::Enter, KeyModifiers::NONE), None);
    }
}
