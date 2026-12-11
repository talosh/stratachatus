//! How well does memory find the right texts? Prints one JSON line per query,
//! for `recall_report.py`.
//!
//!   recall_bench cases <embed url> <model> <dir>
//!   recall_bench longmemeval <embed url> <model> <dir> <file.json> <every nth>
//!
//! `cases`: recall_cases.json. `longmemeval`: LongMemEval-S, long chats with a
//! made-up user; each chat is archived as chatus would and then asked its
//! own question, and another chat's (which nothing in it answers). Databases
//! stay in <dir>, so a second run only asks.

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use rusqlite::Connection;
use serde_json::{Value, json};
use stratachatus::config::settings::{AppConfig, MemoryConfig, ServerConfig};
use stratachatus::memory::__test::{EmbeddingClient, Table, matches};
use stratachatus::memory::{Kind, MemoryService, Scope};

struct Env {
    cfg: AppConfig,
    embed: EmbeddingClient,
    model: String,
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// bge's instruction for queries; measured beside the plain query.
const PREFIX: &str = "Represent this sentence for searching relevant passages: ";

async fn ask(
    env: &Env,
    svc: &MemoryService,
    db: &Path,
    table: Table,
    query: &str,
    label: impl Fn(i64, &str) -> Value,
) -> Value {
    let t = Instant::now();
    let mut v = env
        .embed
        .embed(vec![query.to_string()])
        .await
        .unwrap()
        .unwrap();
    let embed_ms = t.elapsed().as_secs_f64() * 1e3;
    let p = format!("{PREFIX}{query}");
    let p = env
        .embed
        .embed(vec![p])
        .await
        .unwrap()
        .unwrap()
        .pop()
        .unwrap();
    let v = v.pop().unwrap();
    let conn = Connection::open(db).unwrap();
    let t = Instant::now();
    let found = matches(&conn, table, &env.model, query, Some(&v)).unwrap();
    let search_ms = t.elapsed().as_secs_f64() * 1e3;
    let prefixed = matches(&conn, table, &env.model, query, Some(&p)).unwrap();
    let name = if table == Table::Memories {
        "memories"
    } else {
        "chunks"
    };
    // what the previous version asked FTS5
    let old: Vec<_> = query
        .split_whitespace()
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect();
    let mut st = conn
        .prepare(&format!(
            "SELECT rowid FROM {name}_fts WHERE {name}_fts MATCH ? ORDER BY bm25({name}_fts) LIMIT 20"
        ))
        .unwrap();
    let bm25: Vec<i64> = st
        .query_map([old.join(" OR ")], |r| r.get(0))
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    let mut st = conn
        .prepare(&format!("SELECT content FROM {name} WHERE id = ?"))
        .unwrap();
    let rows: Vec<Value> = found
        .iter()
        .map(|m| {
            let text: String = st.query_row([m.id], |r| r.get(0)).unwrap();
            let sim_p = prefixed
                .iter()
                .find(|x| x.id == m.id)
                .and_then(|x| x.similarity);
            json!({"sim": m.similarity, "sim_p": sim_p, "words": m.words, "chars": text.len(),
                   "bm25": bm25.iter().position(|b| *b == m.id), "label": label(m.id, &text)})
        })
        .collect();
    let t = Instant::now();
    let used = svc.recall(query, "").await.unwrap();
    let recall_ms = t.elapsed().as_secs_f64() * 1e3;
    let used: Vec<Value> = used.iter().map(|u| label(u.id, &u.content)).collect();
    json!({"query": query, "embed_ms": embed_ms, "search_ms": search_ms, "recall_ms": recall_ms,
           "rows": rows, "used": used})
}

#[tokio::main]
async fn main() {
    let a: Vec<String> = std::env::args().collect();
    let dir = Path::new(&a[4]);
    let server = ServerConfig {
        name: "e".into(),
        url: a[2].clone(),
        api_key: None,
    };
    let mut cfg = AppConfig::default();
    cfg.servers.insert("e".into(), server.clone());
    cfg.memory = MemoryConfig {
        enabled: true,
        embedding_model: a[3].clone(),
        embedding_server: "e".into(),
        embed_max_chars: 800,
        embedding_query_prefix: PREFIX.into(),
        ..MemoryConfig::default()
    };
    let env = Arc::new(Env {
        cfg,
        embed: EmbeddingClient::new(server, a[3].clone()).with_max_chars(800),
        model: a[3].clone(),
    });
    // the service's databases: <dir>/<name>/.llama-chat/memory.db, and an empty global one
    let open = async |env: &Env, name: &str| {
        let d = dir.join(name);
        std::fs::create_dir_all(&d).unwrap();
        let mut cfg = env.cfg.clone();
        cfg.memory.global_db = Some(d.join("global.db"));
        let svc = MemoryService::open(&cfg, &d).await.unwrap();
        (svc, d.join(".llama-chat/memory.db"))
    };

    if a[1] == "cases" {
        let cases: Value = serde_json::from_str(include_str!("recall_cases.json")).unwrap();
        let _ = std::fs::remove_dir_all(dir.join("cases"));
        let (svc, db) = open(&env, "cases").await;
        let mut names = std::collections::HashMap::new();
        for (name, text) in cases["memories"].as_object().unwrap() {
            let text = text.as_str().unwrap().to_string();
            let id = svc.save(text, Kind::Project, Scope::Project).await.unwrap();
            names.insert(id, name.clone());
        }
        for c in cases["cases"].as_array().unwrap() {
            let q = c[1].as_str().unwrap();
            let mut r = ask(&env, &svc, &db, Table::Memories, q, |id, _| {
                json!(names[&id])
            })
            .await;
            r["group"] = c[0].clone();
            r["want"] = c[2].clone();
            r["stale"] = c[3].clone();
            println!("{r}");
        }
        return;
    }

    let all: Vec<Value> =
        serde_json::from_reader(std::io::BufReader::new(std::fs::File::open(&a[5]).unwrap()))
            .unwrap();
    let nth: usize = a[6].parse().unwrap();
    let picked: Vec<Value> = all.into_iter().step_by(nth).collect();
    let picked = Arc::new(picked);
    let mut jobs = futures::stream::FuturesUnordered::new();
    let gate = Arc::new(tokio::sync::Semaphore::new(6));
    for i in 0..picked.len() {
        let (picked, env, gate) = (picked.clone(), env.clone(), gate.clone());
        let open = &open;
        jobs.push(async move {
            let _g = gate.acquire().await.unwrap();
            let q = &picked[i];
            let (svc, db) = open(&env, q["question_id"].as_str().unwrap()).await;
            let done = db.with_file_name("done");
            if !done.exists() {
                for s in q["haystack_sessions"].as_array().unwrap() {
                    let id = svc.begin_session(None, None).await.unwrap();
                    for t in s.as_array().unwrap() {
                        let text = t["content"].as_str().unwrap().to_string();
                        svc.archive_turn(id, t["role"].as_str().unwrap(), text)
                            .await
                            .unwrap();
                    }
                }
                std::fs::write(done, "").unwrap();
            }
            let mut answers = Vec::new();
            for s in q["haystack_sessions"].as_array().unwrap() {
                for t in s.as_array().unwrap() {
                    if t["has_answer"] == true {
                        answers.push(one_line(t["content"].as_str().unwrap()));
                    }
                }
            }
            // which answer turn a chunk belongs to
            let label = |_: i64, text: &str| json!(answers.iter().position(|a| a.contains(text)));
            let other = &picked[(i + picked.len() / 2) % picked.len()];
            let mut out = Vec::new();
            for (own, q) in [(true, q), (false, other)] {
                let text = q["question"].as_str().unwrap();
                let mut r = ask(&env, &svc, &db, Table::Chunks, text, label).await;
                r["group"] = if own {
                    q["question_type"].clone()
                } else {
                    json!("none")
                };
                r["id"] = q["question_id"].clone();
                r["answers"] = json!(answers.len());
                out.push(r);
            }
            out
        });
    }
    use futures::StreamExt;
    while let Some(out) = jobs.next().await {
        for r in out {
            println!("{r}");
        }
    }
}
