//! Live check of the embedding-limit handling against a real server.
//! Skipped unless LLAMA_CHAT_EMBED_URL is set (e.g. http://127.0.0.1:8095/v1);
//! LLAMA_CHAT_EMBED_MAX_CHARS sets memory.embed_max_chars (default 800).

use std::time::Duration;

use llama_chat::config::settings::{AppConfig, MemoryConfig, ServerConfig};
use llama_chat::memory::{MemoryService, Scope};

#[tokio::test]
async fn code_dense_turn_archives_with_vectors_under_a_512_token_model() {
    let Some(url) = std::env::var_os("LLAMA_CHAT_EMBED_URL") else {
        eprintln!("skipping: LLAMA_CHAT_EMBED_URL not set");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::default();
    cfg.servers.insert(
        "local".into(),
        ServerConfig {
            name: "local".into(),
            url: url.to_string_lossy().into_owned(),
            api_key: None,
        },
    );
    cfg.memory = MemoryConfig {
        enabled: true,
        embedding_model: std::env::var("LLAMA_CHAT_EMBED_MODEL").unwrap_or_else(|_| "bge".into()),
        embedding_server: "local".into(),
        embed_max_chars: std::env::var("LLAMA_CHAT_EMBED_MAX_CHARS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(800),
        // never touch the real ~/.config/llama-chat/memory.db
        global_db: Some(tmp.path().join("global.db")),
        ..MemoryConfig::default()
    };
    let svc = tokio::time::timeout(
        Duration::from_secs(20),
        MemoryService::open(&cfg, tmp.path()),
    )
    .await
    .expect("timeout")
    .expect("open");

    // 420 "words" of Rust = ~1560 real tokens: three times bge-small's limit.
    let code =
        "fn main() { let x: Vec<u32> = (0..10).map(|i| i * 2).collect(); println!(\"{:?}\", x); } "
            .repeat(30);
    let sid = svc
        .begin_session(Some("local".into()), Some("m".into()))
        .await
        .expect("session");
    svc.archive_turn(sid, "assistant", code)
        .await
        .expect("archive");

    // Every archived chunk must have a vector (none lost to an oversized batch).
    let (chunks, vecs) = svc.__test_chunk_and_vector_counts(Scope::Project).await;
    assert!(chunks > 1, "expected several chunks, got {chunks}");
    assert_eq!(vecs, chunks, "{vecs} vectors for {chunks} chunks");

    // A long query is truncated for its vector instead of failing.
    let long_query = "why does the iterator map collect into a vector ".repeat(200);
    svc.recall(&long_query, "")
        .await
        .expect("recall with an over-long query");
}
