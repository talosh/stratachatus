//! Rolling-window chunker used to slice assistant/user messages into
//! embeddable pieces. Approximates tokens by whitespace-separated words
//! — good enough for chunk boundaries, and avoids pulling in a BPE crate.
//!
//! Words undercount real tokens badly for code (420 words of Rust measured
//! 1562 tokens), so an optional character cap keeps chunks inside an embedding
//! model's hard limit (bge-small: 512 tokens).

const WINDOW_TOKENS: usize = 500;
const OVERLAP_TOKENS: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkSlice {
    pub text: String,
    pub token_count: usize,
}

/// Chunking limits. `max_chars == 0` means no character cap (word window only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkLimits {
    pub window_words: usize,
    pub overlap_words: usize,
    pub max_chars: usize,
}

impl Default for ChunkLimits {
    fn default() -> Self {
        Self {
            window_words: WINDOW_TOKENS,
            overlap_words: OVERLAP_TOKENS,
            max_chars: 0,
        }
    }
}

/// Split `input` into overlapping ~500-token windows. Inputs shorter than
/// one window produce a single chunk. Empty input produces no chunks.
/// (The app uses `split_with`; this stays for the tests and the lib API.)
#[allow(dead_code)]
pub fn split(input: &str) -> Vec<ChunkSlice> {
    split_with(input, ChunkLimits::default())
}

/// Split with explicit limits. Each chunk has at most `window_words` words and,
/// if `max_chars > 0`, at most `max_chars` characters (words joined by single
/// spaces); consecutive chunks share up to `overlap_words` words. A single word
/// longer than `max_chars` is cut into pieces. No input text is dropped.
pub fn split_with(input: &str, lim: ChunkLimits) -> Vec<ChunkSlice> {
    let window = lim.window_words.max(1);
    let overlap = lim.overlap_words.min(window - 1);
    let max_chars = lim.max_chars;

    let words: Vec<String> = if max_chars == 0 {
        input.split_whitespace().map(str::to_string).collect()
    } else {
        input
            .split_whitespace()
            .flat_map(|w| {
                let chars: Vec<char> = w.chars().collect();
                chars
                    .chunks(max_chars)
                    .map(|c| c.iter().collect::<String>())
                    .collect::<Vec<_>>()
            })
            .collect()
    };
    if words.is_empty() {
        return Vec::new();
    }
    // Short input: keep the original text (formatting included) as one chunk.
    if words.len() <= window && (max_chars == 0 || input.chars().count() <= max_chars) {
        return vec![ChunkSlice {
            text: input.to_string(),
            token_count: words.len(),
        }];
    }

    let mut out = Vec::new();
    let mut start = 0usize;
    while start < words.len() {
        let mut end = start;
        let mut len = 0usize;
        while end < words.len() && end - start < window {
            let add = words[end].chars().count() + usize::from(end > start);
            if max_chars > 0 && len + add > max_chars {
                break;
            }
            len += add;
            end += 1;
        }
        out.push(ChunkSlice {
            text: words[start..end].join(" "),
            token_count: end - start,
        });
        if end == words.len() {
            break;
        }
        // Overlap with the previous chunk — at most a quarter of it, so a
        // char-capped short chunk does not degrade into one-word steps — and
        // always make progress.
        let ov = overlap.min((end - start) / 4);
        start = (end - ov).max(start + 1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_produces_nothing() {
        assert!(split("").is_empty());
        assert!(split("   \t\n").is_empty());
    }

    #[test]
    fn short_input_one_chunk() {
        let chunks = split("hello world this is short");
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].token_count, 5);
    }

    #[test]
    fn exactly_window_one_chunk() {
        let text: String = (0..WINDOW_TOKENS).map(|i| format!("w{i} ")).collect();
        let chunks = split(text.trim());
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].token_count, WINDOW_TOKENS);
    }

    #[test]
    fn longer_than_window_overlaps() {
        let text: String = (0..WINDOW_TOKENS + 100).map(|i| format!("w{i} ")).collect();
        let chunks = split(text.trim());
        assert!(chunks.len() >= 2);
        // Check overlap: last 50 tokens of chunk 0 == first 50 tokens of chunk 1
        let c0: Vec<&str> = chunks[0].text.split_whitespace().collect();
        let c1: Vec<&str> = chunks[1].text.split_whitespace().collect();
        let tail = &c0[c0.len() - OVERLAP_TOKENS..];
        let head = &c1[..OVERLAP_TOKENS];
        assert_eq!(tail, head);
    }

    #[test]
    fn utf8_safe() {
        let text = "αβγ δεζ ηθι κλμ";
        let chunks = split(text);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].token_count, 4);
    }

    fn capped(max_chars: usize) -> ChunkLimits {
        ChunkLimits {
            window_words: 500,
            overlap_words: 50,
            max_chars,
        }
    }

    #[test]
    fn char_cap_bounds_every_chunk() {
        let code = "fn main() { let x: Vec<u32> = (0..10).map(|i| i * 2).collect(); } ".repeat(40);
        let chunks = split_with(&code, capped(800));
        assert!(chunks.len() > 1);
        for c in &chunks {
            assert!(
                c.text.chars().count() <= 800,
                "chunk of {} chars",
                c.text.chars().count()
            );
        }
    }

    #[test]
    fn char_cap_keeps_all_words() {
        let text: String = (0..300).map(|i| format!("word{i} ")).collect();
        let chunks = split_with(text.trim(), capped(200));
        for i in 0..300 {
            let w = format!("word{i}");
            assert!(
                chunks
                    .iter()
                    .any(|c| c.text.split_whitespace().any(|x| x == w)),
                "{w} lost"
            );
        }
    }

    #[test]
    fn char_cap_overlap_stays_proportional() {
        // ~25 words per 200-char chunk: overlap must shrink, not step word by word.
        let text: String = (0..1000).map(|i| format!("word{i} ")).collect();
        let chunks = split_with(text.trim(), capped(200));
        let words: usize = chunks.iter().map(|c| c.token_count).sum();
        assert!(
            words < 1000 * 14 / 10,
            "{words} words for 1000 input words: overlap too large"
        );
    }

    #[test]
    fn overlong_single_word_is_cut() {
        let blob = "x".repeat(2500);
        let chunks = split_with(&blob, capped(800));
        assert!(chunks.iter().all(|c| c.text.chars().count() <= 800));
        assert_eq!(chunks.iter().map(|c| c.text.len()).sum::<usize>(), 2500);
    }

    #[test]
    fn short_input_under_cap_keeps_formatting() {
        let text = "line one\n  line two";
        let chunks = split_with(text, capped(800));
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].text, text);
    }

    #[test]
    fn zero_cap_matches_plain_split() {
        let text: String = (0..1200).map(|i| format!("w{i} ")).collect();
        assert_eq!(split_with(text.trim(), capped(0)), split(text.trim()));
    }
}
