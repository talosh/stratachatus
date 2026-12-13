//! Opt-in end-to-end benchmark of context maintenance against a live Strata
//! server. Synthetic conversation data only. The same file runs against older
//! releases; only the `shim` module differs between versions.
//!
//! CHATUS_BENCH_OUT=/tmp/run.json cargo test bench_context -- --ignored --nocapture
//! Optional: CHATUS_BENCH_GAP (seconds after each reply, default 30),
//! CHATUS_BENCH_TURNS (default 8), CHATUS_BENCH_EXCHANGES (default 43),
//! CHATUS_BENCH_DUMP=/tmp/workload.json (write the workload and stop).
use crate::api::client::{ApiClient, StreamEvent};
use crate::api::types::{FunctionCall, Message, ToolCall};
use crate::app::App;
use crate::config::{mcp_config::McpConfig, settings::AppConfig};
use crate::event::AppEvent;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

const URL: &str = "http://127.0.0.1:8080/v1";
const TICK: Duration = Duration::from_secs(10);

#[derive(Default)]
pub(crate) struct Rec {
    first: Option<Instant>,
    done: Option<Instant>,
    error: Option<String>,
}

#[cfg(not(bench_old))]
mod shim {
    use super::*;
    pub const VERSION: &str = env!("CARGO_PKG_VERSION");
    pub fn dispatch(app: &mut App, ev: AppEvent, rec: &mut Rec) {
        match ev {
            AppEvent::Turn { turn, event } if turn == app.turn => dispatch(app, *event, rec),
            AppEvent::Stream(id, e) if id == app.request_seq => stream(app, e, rec),
            AppEvent::StreamFailed(id, e) if id == app.request_seq => {
                rec.error = Some(e.clone());
                app.handle_stream_failed(e);
            }
            AppEvent::CompactDone { id } => app.collect_compaction(id),
            AppEvent::CacheWarmed {
                id,
                kind,
                secs,
                prompt_tokens,
                error,
            } => app.on_cache_warmed(id, kind, secs, prompt_tokens, error),
            _ => {}
        }
    }
    pub fn before_user(app: &mut App) {
        app.preempt_maintenance();
    }
    pub fn configure(cfg: &mut AppConfig) {
        if let Some(f) = std::env::var("CHATUS_BENCH_SOFT")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            cfg.context.soft_compact_threshold = f;
        }
    }
    pub fn conversation(app: &App) -> Vec<Message> {
        app.conversation.to_vec()
    }
    /// The 0.5.15 main loop checks after every event once the queue is empty.
    pub fn idle(app: &mut App, _tick: bool) {
        app.maybe_idle_compact();
    }
    pub fn compaction(app: &App) -> Option<&'static str> {
        app.compaction.as_ref().map(|_| {
            if app.idle_compaction() {
                "segment"
            } else {
                "full"
            }
        })
    }
    pub fn set_history(app: &mut App, m: Vec<Message>) {
        app.conversation = m.into();
        app.ledger = Default::default();
    }
    pub fn report(app: &App) -> Value {
        let summaries: Vec<_> = app
            .ledger
            .records
            .values()
            .filter_map(|r| r.summary.clone())
            .collect();
        json!({
            "ledger": app.ledger_report(),
            "log": app.ledger.log,
            "summaries": summaries,
            "last_summary": app.last_summary,
        })
    }
}

#[cfg(bench_old)]
mod shim {
    use super::*;
    pub const VERSION: &str = env!("CARGO_PKG_VERSION");
    pub fn dispatch(app: &mut App, ev: AppEvent, rec: &mut Rec) {
        match ev {
            AppEvent::Turn { turn, event } if turn == app.turn => dispatch(app, *event, rec),
            AppEvent::Stream(e) => stream(app, e, rec),
            AppEvent::StreamFailed(e) => {
                rec.error = Some(e.clone());
                app.handle_stream_failed(e);
            }
            AppEvent::CompactDone { id, outcome } => app.finish_compaction(id, outcome),
            AppEvent::CacheWarmed {
                kind,
                secs,
                prompt_tokens,
                error,
            } => app.on_cache_warmed(kind, secs, prompt_tokens, error),
            _ => {}
        }
    }
    pub fn before_user(_: &mut App) {}
    pub fn configure(_: &mut AppConfig) {}
    pub fn conversation(app: &App) -> Vec<Message> {
        app.conversation.clone()
    }
    /// The 0.5.14 main loop checks on its 10-second idle tick.
    pub fn idle(app: &mut App, tick: bool) {
        if tick {
            app.maybe_idle_compact();
        }
    }
    pub fn compaction(app: &App) -> Option<&'static str> {
        app.compaction.as_ref().map(|_| "full")
    }
    pub fn set_history(app: &mut App, m: Vec<Message>) {
        app.conversation = m;
    }
    pub fn report(app: &App) -> Value {
        json!({ "last_summary": app.last_summary })
    }
}

fn stream(app: &mut App, e: StreamEvent, rec: &mut Rec) {
    let visible =
        matches!(&e, StreamEvent::Token(t) | StreamEvent::Reasoning(t) if !t.trim().is_empty());
    if visible && rec.first.is_none() {
        rec.first = Some(Instant::now());
    }
    let done = matches!(e, StreamEvent::Done);
    app.handle_stream_event(e);
    if done && rec.done.is_none() {
        rec.done = Some(Instant::now());
    }
}

/// (description asked for, exact value expected in the answer)
fn facts() -> Vec<(&'static str, &'static str)> {
    vec![
        ("the retry limit code of the billing worker", "RL-4821"),
        ("the port of the metrics sidecar", "7319"),
        ("the codename of the storage migration", "BLUE HERON"),
        (
            "the path of the feature-flag file",
            "config/flags/rollout-v3.yaml",
        ),
        ("the maximum ingest batch size that was agreed", "1536"),
        ("the commit that introduced the deadlock", "9f3c2ab"),
        ("the auth handshake timeout in milliseconds", "450"),
        (
            "the environment variable that disables telemetry",
            "CHATUS_NO_TELEMETRY_7",
        ),
        (
            "the name of the failing integration test",
            "test_reconnect_after_partial_flush",
        ),
        ("the cache eviction policy that was chosen", "LFU-W"),
    ]
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

const WORDS: &[&str] = &[
    "buffer", "cursor", "ledger", "socket", "shard", "batch", "token", "frame", "queue", "index",
    "lease", "chunk", "epoch", "route", "store", "probe", "codec", "slot", "range", "delta",
];

fn code(k: usize, lines: usize, rng: &mut Lcg) -> String {
    let mut s = format!("// src/module_{k}.rs\nuse crate::runtime::{{Context, Error}};\n\n");
    for j in 0..lines {
        let a = WORDS[rng.next(20) as usize];
        let b = WORDS[rng.next(20) as usize];
        if j % 12 == 0 {
            s.push_str(&format!(
                "pub fn {a}_{b}_{k}_{j}(ctx: &mut Context) -> Result<u64, Error> {{\n"
            ));
        } else if j % 12 == 11 {
            s.push_str(&format!("    Ok({a}_{j} ^ {})\n}}\n", rng.next(1 << 20)));
        } else {
            let c = WORDS[rng.next(20) as usize];
            let d = WORDS[rng.next(20) as usize];
            s.push_str(&format!(
                "    let {a}_{c} = ctx.{b}_{d}(&{c}, Mode::{}).map_err(Error::{b})?;\n",
                ["Strict", "Lenient", "Cached", "Direct"][rng.next(4) as usize]
            ));
        }
    }
    s
}

fn msg(role: &str, content: String) -> Message {
    Message {
        role: role.into(),
        content: Some(content),
        tool_calls: None,
        tool_call_id: None,
        reasoning_content: None,
    }
}

/// System prompt, then `exchanges` user → tool call → tool result → reply
/// rounds. Facts sit in the oldest 75% of the history, alternately in a user
/// message and in a tool result.
fn workload(nonce: u64, exchanges: usize) -> Vec<Message> {
    let mut rng = Lcg(42);
    let facts = facts();
    let span = exchanges * 3 / 4;
    let at: BTreeMap<usize, usize> = (0..facts.len())
        .map(|i| (1 + i * (span - 1) / facts.len(), i))
        .collect();
    let mut out = vec![msg(
        "system",
        format!(
            "Session {nonce}. You are a coding assistant working in a Rust repository. \
             Answer briefly. Use tools only when asked to."
        ),
    )];
    for k in 0..exchanges {
        let fact = at.get(&k).map(|&i| {
            let (what, value) = facts[i];
            format!("Record for later: {what} is {value}.")
        });
        let mut ask = format!("Task {k}: read src/module_{k}.rs and summarise what it does.");
        if let (Some(f), true) = (&fact, k % 2 == 0) {
            ask = format!("{ask} {f}");
        }
        out.push(msg("user", ask));
        let id = format!("call_{k}");
        out.push(Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![ToolCall {
                id: id.clone(),
                call_type: "function".into(),
                function: FunctionCall {
                    name: "read_file".into(),
                    arguments: json!({ "path": format!("src/module_{k}.rs") }).to_string(),
                },
            }]),
            tool_call_id: None,
            reasoning_content: None,
        });
        let mut body = code(k, 60, &mut rng);
        if let (Some(f), false) = (&fact, k % 2 == 0) {
            body.insert_str(body.find("\n\n").unwrap(), &format!("\n// {f}"));
        }
        out.push(Message {
            tool_call_id: Some(id),
            ..msg("tool", body)
        });
        out.push(msg(
            "assistant",
            format!(
                "Module {k} defines {} fallible functions over a shared Context; each folds \
                 {} lookups into a u64 checksum. No unsafe code, no global state.",
                5,
                WORDS[k % 20]
            ),
        ));
    }
    out
}

fn turn_text(t: usize, rng: &mut Lcg) -> String {
    let mut s = format!("Build {t} finished. Latest build log excerpt:\n");
    for _ in 0..160 {
        let a = WORDS[rng.next(20) as usize];
        let b = WORDS[rng.next(20) as usize];
        s.push_str(&format!(
            "[build {t}] compiling {a}_{b} crate in release mode: {} warnings, finished\n",
            ["no", "two", "three"][rng.next(3) as usize]
        ));
    }
    s.push_str("\nReply with exactly one word: OK. Do not call tools.");
    s
}

fn final_question() -> String {
    let mut s = String::from(
        "Without calling tools, answer from this conversation only. Give each value exactly, \
         one per line, numbered:\n",
    );
    for (i, (what, _)) in facts().iter().enumerate() {
        s.push_str(&format!("{}. {what}\n", i + 1));
    }
    s
}

fn epoch() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

async fn metrics(http: &reqwest::Client, key: &Option<String>) -> Value {
    let mut req = http
        .get("http://127.0.0.1:8080/metrics")
        .timeout(Duration::from_secs(10));
    if let Some(k) = key {
        req = req.bearer_auth(k);
    }
    match req.send().await {
        Ok(r) => r.json().await.unwrap_or(Value::Null),
        Err(_) => Value::Null,
    }
}

/// Process events until `until` holds or `deadline` passes.
async fn pump(
    app: &mut App,
    rx: &mut mpsc::UnboundedReceiver<AppEvent>,
    rec: &mut Rec,
    next_tick: &mut Instant,
    deadline: Instant,
    until: impl Fn(&App, &Rec) -> bool,
    seen: &mut Vec<&'static str>,
) {
    loop {
        if let Some(kind) = shim::compaction(app)
            && seen.last() != Some(&kind)
        {
            seen.push(kind);
        }
        if until(app, rec) || Instant::now() >= deadline {
            return;
        }
        let wake = (*next_tick).min(deadline);
        match tokio::time::timeout_at(wake.into(), rx.recv()).await {
            Ok(Some(ev)) => {
                shim::dispatch(app, ev, rec);
                if rx.is_empty() {
                    shim::idle(app, false);
                }
            }
            Ok(None) => return,
            Err(_) => {
                if Instant::now() >= *next_tick {
                    *next_tick = Instant::now() + TICK;
                    shim::idle(app, true);
                }
            }
        }
    }
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the configured Strata server on localhost:8080"]
async fn bench_context() {
    let gap = Duration::from_secs(env("CHATUS_BENCH_GAP", 30));
    let turns = env("CHATUS_BENCH_TURNS", 8) as usize;
    let exchanges = env("CHATUS_BENCH_EXCHANGES", 43) as usize;
    let nonce = epoch() as u64;
    if let Ok(path) = std::env::var("CHATUS_BENCH_DUMP") {
        let mut rng = Lcg(7);
        let mut all = workload(nonce, exchanges);
        all.extend((1..=turns).map(|t| msg("user", turn_text(t, &mut rng))));
        std::fs::write(path, serde_json::to_vec(&all).unwrap()).unwrap();
        return;
    }
    let path = dirs::config_dir().unwrap().join("chatus/config.toml");
    let mut cfg = AppConfig::load(&path).unwrap();
    cfg.context = Default::default();
    shim::configure(&mut cfg);
    let server = cfg.servers.values().find(|s| s.url == URL).unwrap().clone();
    let key = server.api_key.clone();
    let client = ApiClient::new(server);
    let http = reqwest::Client::new();
    let m0 = metrics(&http, &key).await;
    let since = m0["totals"]["since"].clone();
    let limit = m0["engine"]["max_context"].as_u64().unwrap();
    cfg.defaults.model = client.list_models().await.unwrap().remove(0);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut app = App::new(cfg, McpConfig::default(), tx, None).unwrap();
    app.api_client = client;
    app.context_limit = Some((limit, "server"));
    app.thinking_level = crate::thinking::Level::Off;
    shim::set_history(&mut app, workload(nonce, exchanges));

    let mut rng = Lcg(7);
    let mut next_tick = Instant::now() + TICK;
    let mut rows = Vec::new();
    let started = Instant::now();
    let mut requests: BTreeMap<String, Value> = BTreeMap::new();
    let mut answer = String::new();
    for t in 1..=turns + 1 {
        let text = if t <= turns {
            turn_text(t, &mut rng)
        } else {
            final_question()
        };
        shim::before_user(&mut app);
        app.conversation.push(msg("user", text));
        let estimate = app.estimate_prompt_tokens();
        let mut rec = Rec::default();
        let mut seen = Vec::new();
        let submit = Instant::now();
        let submit_epoch = epoch();
        app.request_next();
        pump(
            &mut app,
            &mut rx,
            &mut rec,
            &mut next_tick,
            submit + Duration::from_secs(900),
            |_, r| r.done.is_some() || r.error.is_some(),
            &mut seen,
        )
        .await;
        let usage = app.last_token_usage.clone();
        let reply = app
            .conversation
            .last()
            .and_then(|m| m.content.clone())
            .unwrap_or_default();
        if t > turns {
            answer = reply.clone();
        }
        assert!(!app.busy(), "turn {t} left work pending (tool call?)");
        let m = metrics(&http, &key).await;
        for r in m["requests"].as_array().into_iter().flatten() {
            requests.insert(r["id"].as_str().unwrap_or("").into(), r.clone());
        }
        let fg = usage.as_ref().and_then(|u| {
            requests
                .values()
                .filter(|r| {
                    r["prompt_tokens"].as_u64() == Some(u64::from(u.prompt_tokens))
                        && r["time"].as_f64().unwrap_or(0.) >= submit_epoch - 1.
                })
                .max_by(|a, b| a["time"].as_f64().partial_cmp(&b["time"].as_f64()).unwrap())
                .cloned()
        });
        let secs = |i: Option<Instant>| i.map(|i| (i - submit).as_secs_f64());
        let row = json!({
            "turn": t,
            "estimate_before": estimate,
            "ttft_s": secs(rec.first),
            "reply_done_s": secs(rec.done),
            "error": rec.error,
            "maintenance_during_turn": seen,
            "prompt_tokens": usage.as_ref().map(|u| u.prompt_tokens),
            "server_reused": fg.as_ref().map(|r| r["reused"].clone()),
            "server_prompt_ms": fg.as_ref().map(|r| r["prompt_ms"].clone()),
            "server_id": fg.as_ref().map(|r| r["id"].clone()),
            "reply": reply.chars().take(60).collect::<String>(),
        });
        println!("{} turn {row}", shim::VERSION);
        rows.push(row);
        if t <= turns {
            let mut idle = Rec::default();
            let mut seen = Vec::new();
            pump(
                &mut app,
                &mut rx,
                &mut idle,
                &mut next_tick,
                Instant::now() + gap,
                |_, _| false,
                &mut seen,
            )
            .await;
            println!("{} gap after turn {t}: {seen:?}", shim::VERSION);
        }
    }
    let total = started.elapsed().as_secs_f64();
    // The final question again, at once, against the state the run left: a
    // different answer than the in-run sample points at sampling, the same at
    // server state.
    let mut asked = shim::conversation(&app);
    asked.pop();
    let mut replays = Vec::new();
    for _ in 0..3 {
        let (stx, mut srx) = mpsc::unbounded_channel();
        let request = app.build_request(asked.clone(), None);
        let _ = app.api_client.chat_stream(request, stx).await;
        let mut text = String::new();
        while let Ok(ev) = srx.try_recv() {
            if let StreamEvent::Token(t) = ev {
                text.push_str(&t);
            }
        }
        replays.push(text);
    }
    let m = metrics(&http, &key).await;
    for r in m["requests"].as_array().into_iter().flatten() {
        requests.insert(r["id"].as_str().unwrap_or("").into(), r.clone());
    }
    let restarted = m["totals"]["since"] != since;
    let recalled: Vec<_> = facts()
        .iter()
        .map(|(_, v)| answer.to_lowercase().contains(&v.to_lowercase()))
        .collect();
    let out = json!({
        "version": shim::VERSION,
        "gap_s": gap.as_secs(),
        "turns": turns,
        "exchanges": exchanges,
        "max_context": limit,
        "server_restarted": restarted,
        "total_s": total,
        "rows": rows,
        "final_answer": answer,
        "facts_recalled": recalled,
        "replays": replays,
        "final_estimate": app.estimate_prompt_tokens(),
        "requests": requests.values().collect::<Vec<_>>(),
        "state": shim::report(&app),
        "final_conversation": shim::conversation(&app),
    });
    if let Ok(p) = std::env::var("CHATUS_BENCH_OUT") {
        std::fs::write(p, serde_json::to_vec_pretty(&out).unwrap()).unwrap();
    }
    println!(
        "{} total {total:.0}s, facts {}/{}, restarted {restarted}",
        shim::VERSION,
        recalled.iter().filter(|r| **r).count(),
        recalled.len()
    );
}

/// Replays a result file's final question with the request a turn sends
/// (tools, effort), to tell what the context holds from how one sample went:
/// CHATUS_BENCH_REPLAY=/tmp/run.json [CHATUS_BENCH_SAMPLES=5] cargo test bench_replay_final -- --ignored --nocapture
#[cfg(not(bench_old))]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires the configured Strata server on localhost:8080"]
async fn bench_replay_final() {
    let Ok(path) = std::env::var("CHATUS_BENCH_REPLAY") else {
        return;
    };
    let run: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut conv: Vec<Message> = serde_json::from_value(run["final_conversation"].clone()).unwrap();
    assert_eq!(conv.pop().map(|m| m.role).as_deref(), Some("assistant"));
    let cfg_path = dirs::config_dir().unwrap().join("chatus/config.toml");
    let mut cfg = AppConfig::load(&cfg_path).unwrap();
    let server = cfg.servers.values().find(|s| s.url == URL).unwrap().clone();
    let client = ApiClient::new(server);
    cfg.defaults.model = client.list_models().await.unwrap().remove(0);
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut app = App::new(cfg, McpConfig::default(), tx, None).unwrap();
    app.thinking_level = crate::thinking::Level::Off;
    let facts = facts();
    for i in 0..env("CHATUS_BENCH_SAMPLES", 5) {
        let (stx, mut srx) = mpsc::unbounded_channel();
        let request = app.build_request(conv.clone(), None);
        client.chat_stream(request, stx).await.unwrap();
        let mut text = String::new();
        while let Ok(ev) = srx.try_recv() {
            if let StreamEvent::Token(t) = ev {
                text.push_str(&t);
            }
        }
        let recalled = facts.iter().filter(|(_, v)| text.contains(v)).count();
        println!(
            "{path} sample {i}: {recalled}/10 facts, {:?}",
            &text[..text.len().min(40)]
        );
    }
}
