//! Finding the saved texts that bear on a message, by meaning (vectors) and
//! by words (FTS5). Both give a number that means the same in any database,
//! so a text that is merely the best of a bad lot can be left out.

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, params};

use crate::memory::types::{Kind, MemoryError, RetrievedItem, Scope, now};
use crate::memory::vectors::{self, Table};

/// How well one saved text fits a query.
#[derive(Debug, Clone, Copy)]
pub struct Match {
    pub id: i64,
    /// Cosine similarity of the vectors; None if either has none.
    pub similarity: Option<f32>,
    /// Share (0..1) of the query's words found in the text, counting rare
    /// words for more.
    pub words: f32,
}

/// Distinct words of a query that are looked up.
const MAX_TERMS: usize = 32;

/// Words too common to say what a query is about.
const STOP_WORDS: &str = " a about above after again all also am an and any are as at be because \
been before being below between both but by can could did do does doing don down during each few \
for from further get go had has have having he her here hers him his how if in into is it its \
just ll let like may me might more most must my need no nor not now of off ok on once one only or \
other our ours out over own please re same shall she should so some such tell than thank thanks \
that the their them then there these they thing this those through to too under until up us use \
using ve very want was we were what when where which while who whom why will with would yes you \
your yours ";

/// The words of a query worth looking up, as FTS5's tokenizer splits them.
fn terms(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    query
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.len() > 1 && !STOP_WORDS.contains(&format!(" {w} ")))
        .filter(|w| seen.insert(w.clone()))
        .take(MAX_TERMS)
        .collect()
}

/// `Match::words` of every text that has any of the query's words.
fn word_matches(
    conn: &Connection,
    table: Table,
    query: &str,
) -> Result<HashMap<i64, f32>, MemoryError> {
    let (texts, fts) = match table {
        Table::Memories => ("memories", "memories_fts"),
        Table::Chunks => ("chunks", "chunks_fts"),
    };
    let mut found: HashMap<i64, f32> = HashMap::new();
    let count: i64 = conn.query_row(&format!("SELECT count(*) FROM {texts}"), [], |r| r.get(0))?;
    if count == 0 {
        return Ok(found);
    }
    let mut stmt = conn.prepare_cached(&format!("SELECT rowid FROM {fts} WHERE {fts} MATCH ?"))?;
    let mut total = 0.0;
    for term in terms(query) {
        let ids: Vec<i64> = stmt
            .query_map(params![format!("\"{term}\"")], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let weight = (1.0 + count as f32 / (ids.len() as f32 + 0.5)).ln();
        total += weight;
        for id in ids {
            *found.entry(id).or_default() += weight;
        }
    }
    found.values_mut().for_each(|w| *w /= total);
    Ok(found)
}

/// Every text that shares a word with the query or has a vector to compare.
pub fn matches(
    conn: &Connection,
    table: Table,
    model: &str,
    query: &str,
    query_vec: Option<&[f32]>,
) -> Result<Vec<Match>, MemoryError> {
    let mut words = word_matches(conn, table, query)?;
    let mut out = Vec::new();
    if let Some(v) = query_vec {
        for (id, similarity) in vectors::search(conn, table, model, v)? {
            out.push(Match {
                id,
                similarity: Some(similarity),
                words: words.remove(&id).unwrap_or(0.0),
            });
        }
    }
    out.extend(words.into_iter().map(|(id, words)| Match {
        id,
        similarity: None,
        words,
    }));
    Ok(out)
}

/// The texts that fit well enough, without their content (see `content`).
pub fn relevant(
    conn: &Connection,
    scope: Scope,
    model: &str,
    query: &str,
    query_vec: Option<&[f32]>,
    cutoffs: Cutoffs,
    half_life_days: u32,
) -> Result<Vec<RetrievedItem>, MemoryError> {
    let mut out = Vec::new();
    for table in [Table::Memories, Table::Chunks] {
        let cutoff = match table {
            Table::Memories => cutoffs.memories,
            Table::Chunks => cutoffs.chunks,
        };
        for m in matches(conn, table, model, query, query_vec)? {
            let Some(score) = score(&m, cutoff) else {
                continue;
            };
            let row = match table {
                Table::Memories => conn.query_row(
                    "SELECT kind, updated_at, last_used_at FROM memories WHERE id = ?",
                    [m.id],
                    |r| Ok((Some(r.get::<_, String>(0)?), r.get(1)?, r.get(2)?)),
                )?,
                Table::Chunks => {
                    conn.query_row("SELECT created_at FROM chunks WHERE id = ?", [m.id], |r| {
                        Ok((None, r.get(0)?, now()))
                    })?
                }
            };
            let (kind, date, last_used): (Option<String>, i64, i64) = row;
            out.push(RetrievedItem {
                id: m.id,
                scope,
                kind: kind.map(|k| Kind::parse(&k).unwrap_or(Kind::Project)),
                date,
                content: String::new(),
                score: score + fresh(now() - last_used, half_life_days),
            });
        }
    }
    Ok(out)
}

/// Added to a score: unused memories give way to others, by at most 0.05.
fn fresh(age_secs: i64, half_life_days: u32) -> f32 {
    let half_lives = age_secs.max(0) as f32 / (half_life_days.max(1) as f32 * 86_400.0);
    0.05 * (0.5_f32.powf(half_lives) - 1.0)
}

/// The least score (see `score`) for a text to be used. Saved messages are
/// long and touch on many things, so they match by chance more easily.
#[derive(Debug, Clone, Copy)]
pub struct Cutoffs {
    pub memories: f32,
    pub chunks: f32,
}

/// Weight of `Match::words` beside the similarity, and the least `words`
/// when there are no vectors. From examples/recall_bench.rs.
const WORDS_WEIGHT: f32 = 0.3;
const MIN_WORDS_ALONE: f32 = 0.5;

/// How far a text is above its cutoff; None below.
fn score(m: &Match, cutoff: f32) -> Option<f32> {
    let above = match m.similarity {
        Some(s) => s + WORDS_WEIGHT * m.words - cutoff,
        // no vector to compare: words alone
        None => m.words - MIN_WORDS_ALONE,
    };
    (above >= 0.0).then_some(above)
}

pub fn content(conn: &Connection, item: &RetrievedItem) -> Result<String, MemoryError> {
    let table = if item.kind.is_some() {
        "memories"
    } else {
        "chunks"
    };
    let sql = format!("SELECT content FROM {table} WHERE id = ?");
    Ok(conn.query_row(&sql, [item.id], |r| r.get(0))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_drop_common_words_punctuation_and_repeats() {
        assert_eq!(
            terms("What's the \"Wi-Fi\" password? The password, please!"),
            ["wi", "fi", "password"]
        );
        assert!(terms("ok, what is it?").is_empty());
    }

    #[test]
    fn words_count_rare_ones_for_more_and_are_stemmed() {
        let mut c = Connection::open_in_memory().unwrap();
        crate::memory::schema::init(&mut c).unwrap();
        for text in [
            "the trip to Porto was booked",
            "a trip by train",
            "another trip",
            "cats",
        ] {
            c.execute(
                "INSERT INTO memories(kind, content, source, created_at, updated_at, last_used_at)
                 VALUES ('user', ?, 'user_command', 0, 0, 0)",
                params![text],
            )
            .unwrap();
        }
        let w = word_matches(&c, Table::Memories, "trips booking porto").unwrap();
        assert!((w[&1] - 1.0).abs() < 1e-6, "{w:?}");
        assert!(w[&2] < 0.3 && w[&2] == w[&3], "{w:?}");
        assert!(!w.contains_key(&4));
        // words nobody saved count against a match
        let w = word_matches(&c, Table::Memories, "train to glasgow tomorrow").unwrap();
        assert!(w[&2] < 0.4, "{w:?}");
    }
}
