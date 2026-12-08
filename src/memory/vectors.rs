//! Embedding vectors in ordinary SQLite tables, one row per text, under the
//! text's own id. A search compares the query with every vector: there is no
//! index to rewrite on each save or to fall out of step between processes,
//! and at 8 bits per number it takes milliseconds for tens of thousands.

use std::cmp::Ordering;

use rusqlite::{Connection, params};

use crate::memory::types::MemoryError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Table {
    Memories,
    Chunks,
}

impl Table {
    /// (table with the texts, table with their vectors)
    fn names(self) -> (&'static str, &'static str) {
        match self {
            Table::Memories => ("memories", "memory_vectors"),
            Table::Chunks => ("chunks", "chunk_vectors"),
        }
    }
}

/// `v` scaled so that its largest number is ±127. Cosine similarity ignores
/// the scale. None if there is no direction (empty, all zeros, not finite).
fn quantize(v: &[f32]) -> Option<Vec<i8>> {
    let max = v.iter().fold(0f32, |m, x| m.max(x.abs()));
    if !v.iter().all(|x| x.is_finite()) || max <= 0.0 {
        return None;
    }
    Some(v.iter().map(|x| (x / max * 127.0).round() as i8).collect())
}

/// Cosine similarity of a quantized query and a stored blob (i8 as u8).
fn cosine(q: &[i8], q_norm: f32, blob: &[u8]) -> Option<f32> {
    if q.len() != blob.len() {
        return None;
    }
    let (mut dot, mut sq) = (0i32, 0i32);
    for (a, b) in q.iter().zip(blob) {
        let b = i32::from(*b as i8);
        dot += i32::from(*a) * b;
        sq += b * b;
    }
    (sq > 0).then(|| dot as f32 / (q_norm * (sq as f32).sqrt()))
}

/// Store the vector of text `id`, if that text (still) exists. A vector that
/// means nothing is skipped: the text is then found by keywords only.
pub fn put(
    conn: &Connection,
    table: Table,
    id: i64,
    model: &str,
    v: &[f32],
) -> Result<(), MemoryError> {
    let Some(q) = quantize(v) else {
        return Ok(());
    };
    let blob: Vec<u8> = q.into_iter().map(|x| x as u8).collect();
    let (texts, vectors) = table.names();
    conn.prepare_cached(&format!(
        "INSERT OR REPLACE INTO {vectors}(id, model, vector)
         SELECT id, ?2, ?3 FROM {texts} WHERE id = ?1"
    ))?
    .execute(params![id, model, blob])?;
    Ok(())
}

/// (id, cosine similarity) of every vector made by `model`, best first.
pub fn search(
    conn: &Connection,
    table: Table,
    model: &str,
    query: &[f32],
) -> Result<Vec<(i64, f32)>, MemoryError> {
    let Some(q) = quantize(query) else {
        return Ok(Vec::new());
    };
    let norm = q.iter().map(|x| f32::from(*x).powi(2)).sum::<f32>().sqrt();
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT id, vector FROM {} WHERE model = ?",
        table.names().1
    ))?;
    let mut rows = stmt.query(params![model])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let blob = r.get_ref(1)?.as_blob().unwrap_or_default();
        if let Some(sim) = cosine(&q, norm, blob) {
            out.push((r.get(0)?, sim));
        }
    }
    out.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));
    Ok(out)
}

/// Up to `limit` texts with an id above `after` that have no vector made by
/// `model`: not embedded yet, or by another model.
pub fn missing(
    conn: &Connection,
    table: Table,
    model: &str,
    after: i64,
    limit: usize,
) -> Result<Vec<(i64, String)>, MemoryError> {
    let (texts, vectors) = table.names();
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT t.id, t.content FROM {texts} t
         WHERE t.id > ?1 AND NOT EXISTS
             (SELECT 1 FROM {vectors} v WHERE v.id = t.id AND v.model = ?2)
         ORDER BY t.id LIMIT ?3"
    ))?;
    let rows = stmt.query_map(params![after, model, limit as i64], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::schema;

    fn db() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        schema::init(&mut c).unwrap();
        c
    }

    fn add(c: &Connection, text: &str) -> i64 {
        c.execute(
            "INSERT INTO memories(kind, content, source, created_at, updated_at, last_used_at)
             VALUES ('user', ?, 'user_command', 0, 0, 0)",
            params![text],
        )
        .unwrap();
        c.last_insert_rowid()
    }

    fn ids(c: &Connection, q: &[f32]) -> Vec<i64> {
        let hits = search(c, Table::Memories, "m", q).unwrap();
        hits.into_iter().map(|h| h.0).collect()
    }

    #[test]
    fn a_text_without_a_vector_does_not_shift_the_others() {
        let c = db();
        let a = add(&c, "a");
        let b = add(&c, "b"); // never embedded
        let d = add(&c, "d");
        put(&c, Table::Memories, a, "m", &[1.0, 0.0, 0.0]).unwrap();
        put(&c, Table::Memories, b, "m", &[]).unwrap();
        put(&c, Table::Memories, d, "m", &[0.0, 1.0, 0.0]).unwrap();
        assert_eq!(ids(&c, &[0.0, 1.0, 0.1]), [d, a]);
    }

    #[test]
    fn deleting_a_text_deletes_its_vector_even_if_the_id_is_reused() {
        let c = db();
        let a = add(&c, "a");
        put(&c, Table::Memories, a, "m", &[1.0, 0.0]).unwrap();
        c.execute("DELETE FROM memories WHERE id = ?", [a]).unwrap();
        assert!(ids(&c, &[1.0, 0.0]).is_empty());
        assert_eq!(add(&c, "b"), a);
        assert!(ids(&c, &[1.0, 0.0]).is_empty());
        // A vector that arrives after its text was deleted is dropped.
        put(&c, Table::Memories, 99, "m", &[1.0, 0.0]).unwrap();
        assert!(ids(&c, &[1.0, 0.0]).is_empty());
    }

    #[test]
    fn vectors_of_another_model_or_size_are_ignored() {
        let c = db();
        let (a, b) = (add(&c, "a"), add(&c, "b"));
        put(&c, Table::Memories, a, "old", &[1.0, 0.0]).unwrap();
        put(&c, Table::Memories, b, "m", &[1.0, 0.0, 0.0]).unwrap();
        assert!(ids(&c, &[1.0, 0.0]).is_empty());
        let todo = missing(&c, Table::Memories, "m", 0, 9).unwrap();
        assert_eq!(todo, [(a, "a".to_string())]);
        put(&c, Table::Memories, a, "m", &[1.0, 0.0]).unwrap();
        assert_eq!(ids(&c, &[1.0, 0.0]), [a]);
    }

    #[test]
    fn similarity_survives_quantization() {
        let c = db();
        let mut x = 1u32;
        let mut vec = || -> Vec<f32> {
            (0..384)
                .map(|_| {
                    x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (x >> 16) as f32 / 65536.0 - 0.45
                })
                .collect()
        };
        let q = vec();
        for _ in 0..50 {
            let v = vec();
            let id = add(&c, "t");
            put(&c, Table::Memories, id, "m", &v).unwrap();
            let dot = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f32>();
            let exact = dot(&q, &v) / (dot(&q, &q) * dot(&v, &v)).sqrt();
            let hits = search(&c, Table::Memories, "m", &q).unwrap();
            let got = hits.iter().find(|h| h.0 == id).unwrap().1;
            assert!((got - exact).abs() < 0.005, "{got} vs {exact}");
        }
    }

    #[test]
    fn vectors_without_a_direction_are_skipped() {
        let c = db();
        let a = add(&c, "a");
        for v in [&[0.0, 0.0][..], &[f32::NAN, 1.0], &[f32::INFINITY, 1.0]] {
            put(&c, Table::Memories, a, "m", v).unwrap();
            assert!(search(&c, Table::Memories, "m", v).unwrap().is_empty());
        }
        assert!(ids(&c, &[1.0, 0.0]).is_empty());
    }
}
