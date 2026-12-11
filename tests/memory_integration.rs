mod common;

use rusqlite::params;

#[test]
fn round_trip_insert_and_select() {
    let (_dir, _path, conn) = common::open_test_db();
    let guard = conn.lock().unwrap();

    guard.execute(
        "INSERT INTO memories(kind, content, source, created_at, updated_at, last_used_at, use_count)
         VALUES ('user', 'Prefers tabs over spaces', 'user_command', 1000, 1000, 1000, 0)",
        [],
    ).unwrap();

    let content: String = guard
        .query_row("SELECT content FROM memories WHERE id = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(content, "Prefers tabs over spaces");
}

#[test]
fn fts_finds_inserted_memory() {
    let (_dir, _path, conn) = common::open_test_db();
    let guard = conn.lock().unwrap();

    guard.execute(
        "INSERT INTO memories(kind, content, source, created_at, updated_at, last_used_at, use_count)
         VALUES ('user', 'The user loves Rust macros', 'user_command', 1000, 1000, 1000, 0)",
        [],
    ).unwrap();

    let hit: i64 = guard
        .query_row(
            "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'rust'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hit, 1);

    let hit2: i64 = guard
        .query_row(
            "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'macros'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hit2, 1);
}

#[test]
fn nearest_vector_comes_first() {
    use stratachatus::memory::__test::{Table, put_vector, search_vectors};
    let (_dir, _path, conn) = common::open_test_db();
    let guard = conn.lock().unwrap();
    for text in ["apple", "banana", "car"] {
        guard
            .execute(
                "INSERT INTO memories(kind, content, source, created_at, updated_at, last_used_at)
                 VALUES ('user', ?, 'user_command', 1000, 1000, 1000)",
                params![text],
            )
            .unwrap();
        let id = guard.last_insert_rowid();
        let v = common::fake_embed(text, 4);
        put_vector(&guard, Table::Memories, id, "m", &v).unwrap();
    }
    for (id, text) in [(1, "apple"), (2, "banana"), (3, "car")] {
        let q = common::fake_embed(text, 4);
        let hits = search_vectors(&guard, Table::Memories, "m", &q).unwrap();
        assert_eq!(hits[0].0, id);
        assert_eq!(hits.len(), 3);
    }
}

#[test]
fn null_embedding_row_is_still_fts_searchable() {
    let (_dir, _path, conn) = common::open_test_db();
    let guard = conn.lock().unwrap();

    // Insert a memory but don't add a vector row
    guard.execute(
        "INSERT INTO memories(kind, content, source, created_at, updated_at, last_used_at, use_count)
         VALUES ('user', 'Some content without embedding', 'user_command', 1000, 1000, 1000, 0)",
        [],
    ).unwrap();

    // FTS should still find it
    let hit: i64 = guard
        .query_row(
            "SELECT COUNT(*) FROM memories_fts WHERE memories_fts MATCH 'embedding'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hit, 1);

    // Vector table should not have it
    let vec_count: i64 = guard
        .query_row("SELECT COUNT(*) FROM memory_vectors", [], |r| r.get(0))
        .unwrap();
    assert_eq!(vec_count, 0);
}

#[test]
fn cascade_delete_session_removes_chunks() {
    let (_dir, _path, conn) = common::open_test_db();
    let guard = conn.lock().unwrap();

    // Create a session
    guard
        .execute(
            "INSERT INTO sessions(started_at, server, model) VALUES (1000, 'test', 'gpt-4')",
            [],
        )
        .unwrap();
    let session_id = guard.last_insert_rowid();

    // Add chunks
    guard
        .execute(
            "INSERT INTO chunks(session_id, seq, role, content, token_count, created_at)
         VALUES (?, 0, 'user', 'hello', 1, 1000)",
            params![session_id],
        )
        .unwrap();
    guard
        .execute(
            "INSERT INTO chunks(session_id, seq, role, content, token_count, created_at)
         VALUES (?, 1, 'assistant', 'hi', 1, 1001)",
            params![session_id],
        )
        .unwrap();

    // Verify chunks exist
    let chunk_count: i64 = guard
        .query_row(
            "SELECT COUNT(*) FROM chunks WHERE session_id = ?",
            params![session_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(chunk_count, 2);

    // Delete session
    guard
        .execute("DELETE FROM sessions WHERE id = ?", params![session_id])
        .unwrap();

    // Chunks should be cascade-deleted
    let chunk_count_after: i64 = guard
        .query_row(
            "SELECT COUNT(*) FROM chunks WHERE session_id = ?",
            params![session_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(chunk_count_after, 0);
}
