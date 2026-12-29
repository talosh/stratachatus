//! `web_search`: backends tried in order until one returns results.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{clip, setup, strip_tags};
use crate::config::settings::WebConfig;

#[derive(Debug, Deserialize)]
struct Args {
    query: String,
    num_results: Option<usize>,
    time_range: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

pub async fn run(arguments: &str) -> Result<String> {
    run_with(arguments, &setup().web).await
}

async fn run_with(arguments: &str, cfg: &WebConfig) -> Result<String> {
    let args: Args = serde_json::from_str(arguments).context("invalid web_search arguments")?;
    let query = args.query.trim();
    if query.is_empty() {
        bail!("empty query");
    }
    let n = args.num_results.unwrap_or(cfg.max_results).clamp(1, 20);
    let range = args
        .time_range
        .as_deref()
        .filter(|r| matches!(*r, "day" | "week" | "month" | "year"));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.timeout_secs))
        .user_agent("chatus")
        .build()?;

    let mut notes = Vec::new();
    let mut searxng_empty = false;
    for backend in &cfg.search_backends {
        let result = match backend.as_str() {
            "searxng" => {
                let r = searxng(&client, cfg, query, n, range, None).await;
                searxng_empty = r.as_ref().map_or_else(no_results, Vec::is_empty);
                r
            }
            "exa" => match key(&cfg.exa_api_key, "EXA_API_KEY") {
                Some(k) => exa(&client, &k, query, n, range).await,
                None => continue,
            },
            "tavily" => match key(&cfg.tavily_api_key, "TAVILY_API_KEY") {
                Some(k) => tavily(&client, &k, query, n, range).await,
                None => continue,
            },
            "brave" => match key(&cfg.brave_api_key, "BRAVE_API_KEY") {
                Some(k) => brave(&client, &k, query, n, range).await,
                None => continue,
            },
            other => {
                notes.push(format!("unknown backend '{other}'"));
                continue;
            }
        };
        match result {
            Ok(hits) if !hits.is_empty() => {
                return Ok(format_hits(query, backend, &hits, n, &notes));
            }
            Ok(_) => notes.push(format!("{backend}: no results")),
            Err(e) => notes.push(format!("{backend}: {e:#}")),
        }
    }
    // Its web engines are often blocked (CAPTCHA, too many requests) while its
    // news engines, which are other ones, still answer.
    if searxng_empty {
        match searxng(&client, cfg, query, n, range, Some("news")).await {
            Ok(hits) if !hits.is_empty() => {
                return Ok(format_hits(query, "searxng, news only", &hits, n, &notes));
            }
            Ok(_) => notes.push("searxng news: no results".into()),
            Err(e) => notes.push(format!("searxng news: {e:#}")),
        }
    }
    if notes.is_empty() {
        bail!("no search backend configured ([web] search_backends)");
    }
    bail!("web search failed: {}", notes.join("; "))
}

/// Whether SearXNG answered, but with nothing (not: it is down).
fn no_results(e: &anyhow::Error) -> bool {
    e.to_string().starts_with(NO_RESULTS)
}

fn key(configured: &Option<String>, env: &str) -> Option<String> {
    configured
        .clone()
        .or_else(|| std::env::var(env).ok())
        .filter(|k| !k.trim().is_empty())
}

pub fn format_hits(query: &str, backend: &str, hits: &[Hit], n: usize, notes: &[String]) -> String {
    let mut out = format!("Search results for \"{query}\" ({backend}):\n");
    for (i, h) in hits.iter().take(n).enumerate() {
        out.push_str(&format!("\n{}. {}\n   {}\n", i + 1, h.title, h.url));
        if !h.snippet.is_empty() {
            out.push_str(&format!("   {}\n", h.snippet));
        }
    }
    if !notes.is_empty() {
        out.push_str(&format!(
            "\n(Earlier backends failed: {})\n",
            notes.join("; ")
        ));
    }
    out.push_str("\nRead a page with web_fetch.");
    out
}

fn hit(title: &str, url: &str, snippet: &str) -> Option<Hit> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let title = strip_tags(title);
    Some(Hit {
        title: if title.is_empty() {
            url.to_string()
        } else {
            title
        },
        url: url.to_string(),
        snippet: clip(&strip_tags(snippet), 300),
    })
}

fn dedupe(mut hits: Vec<Hit>) -> Vec<Hit> {
    let mut seen = std::collections::HashSet::new();
    hits.retain(|h| seen.insert(h.url.trim_end_matches('/').to_string()));
    hits
}

async fn get_json(req: reqwest::RequestBuilder) -> Result<Value> {
    let resp = req.send().await?;
    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        bail!("HTTP {status}: {}", clip(body.trim(), 200));
    }
    serde_json::from_str(&body).context("response is not JSON")
}

// --- SearXNG -------------------------------------------------------------

const NO_RESULTS: &str = "no results";

async fn searxng(
    client: &reqwest::Client,
    cfg: &WebConfig,
    q: &str,
    n: usize,
    range: Option<&str>,
    category: Option<&str>,
) -> Result<Vec<Hit>> {
    let mut req = client
        .get(format!("{}/search", cfg.searxng_url.trim_end_matches('/')))
        .query(&[("q", q), ("format", "json")]);
    if let Some(r) = range {
        req = req.query(&[("time_range", r)]);
    }
    if let Some(c) = category {
        req = req.query(&[("categories", c)]);
    }
    let v = get_json(req)
        .await
        .with_context(|| format!("SearXNG at {}", cfg.searxng_url))?;
    let hits = parse_searxng(&v);
    if hits.is_empty()
        && let Some(u) = v["unresponsive_engines"]
            .as_array()
            .filter(|u| !u.is_empty())
    {
        let names: Vec<String> = u
            .iter()
            .filter_map(|e| {
                e.as_array().map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
            })
            .collect();
        bail!("{NO_RESULTS}; engines failing: {}", names.join(", "));
    }
    Ok(hits.into_iter().take(n).collect())
}

pub fn parse_searxng(v: &Value) -> Vec<Hit> {
    let hits = v["results"]
        .as_array()
        .map(|rs| {
            rs.iter()
                .filter_map(|r| {
                    hit(
                        r["title"].as_str().unwrap_or(""),
                        r["url"].as_str().unwrap_or(""),
                        r["content"].as_str().unwrap_or(""),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    dedupe(hits)
}

// --- Exa -----------------------------------------------------------------

fn days(range: &str) -> i64 {
    match range {
        "day" => 1,
        "week" => 7,
        "month" => 31,
        _ => 366,
    }
}

async fn exa(
    client: &reqwest::Client,
    key: &str,
    q: &str,
    n: usize,
    range: Option<&str>,
) -> Result<Vec<Hit>> {
    let mut body = json!({
        "query": q,
        "numResults": n,
        "contents": {"text": {"maxCharacters": 400}}
    });
    if let Some(r) = range {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()) as i64;
        body["startPublishedDate"] = json!(format!(
            "{}T00:00:00.000Z",
            crate::system_prompt::date_of(secs - days(r) * 86_400)
        ));
    }
    let v = get_json(
        client
            .post("https://api.exa.ai/search")
            .header("x-api-key", key)
            .json(&body),
    )
    .await
    .context("Exa")?;
    Ok(parse_exa(&v))
}

pub fn parse_exa(v: &Value) -> Vec<Hit> {
    let hits = v["results"]
        .as_array()
        .map(|rs| {
            rs.iter()
                .filter_map(|r| {
                    let snippet = r["highlights"]
                        .as_array()
                        .map(|h| {
                            h.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(" … ")
                        })
                        .filter(|s| !s.is_empty())
                        .or_else(|| r["text"].as_str().map(String::from))
                        .unwrap_or_default();
                    hit(
                        r["title"].as_str().unwrap_or(""),
                        r["url"].as_str().unwrap_or(""),
                        &snippet,
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    dedupe(hits)
}

// --- Tavily --------------------------------------------------------------

async fn tavily(
    client: &reqwest::Client,
    key: &str,
    q: &str,
    n: usize,
    range: Option<&str>,
) -> Result<Vec<Hit>> {
    let mut body = json!({"query": q, "max_results": n, "search_depth": "basic"});
    if let Some(r) = range {
        body["time_range"] = json!(r);
    }
    let v = get_json(
        client
            .post("https://api.tavily.com/search")
            .bearer_auth(key)
            .json(&body),
    )
    .await
    .context("Tavily")?;
    Ok(parse_tavily(&v))
}

pub fn parse_tavily(v: &Value) -> Vec<Hit> {
    let hits = v["results"]
        .as_array()
        .map(|rs| {
            rs.iter()
                .filter_map(|r| {
                    hit(
                        r["title"].as_str().unwrap_or(""),
                        r["url"].as_str().unwrap_or(""),
                        r["content"].as_str().unwrap_or(""),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    dedupe(hits)
}

// --- Brave ---------------------------------------------------------------

async fn brave(
    client: &reqwest::Client,
    key: &str,
    q: &str,
    n: usize,
    range: Option<&str>,
) -> Result<Vec<Hit>> {
    let count = n.min(20).to_string();
    let mut req = client
        .get("https://api.search.brave.com/res/v1/web/search")
        .header("X-Subscription-Token", key)
        .header("Accept", "application/json")
        .query(&[("q", q), ("count", count.as_str())]);
    if let Some(r) = range {
        let f = match r {
            "day" => "pd",
            "week" => "pw",
            "month" => "pm",
            _ => "py",
        };
        req = req.query(&[("freshness", f)]);
    }
    let v = get_json(req).await.context("Brave")?;
    Ok(parse_brave(&v))
}

pub fn parse_brave(v: &Value) -> Vec<Hit> {
    let hits = v["web"]["results"]
        .as_array()
        .map(|rs| {
            rs.iter()
                .filter_map(|r| {
                    hit(
                        r["title"].as_str().unwrap_or(""),
                        r["url"].as_str().unwrap_or(""),
                        r["description"].as_str().unwrap_or(""),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    dedupe(hits)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searxng_parsing_dedupes_and_strips() {
        let v = json!({"results": [
            {"title": "Ratatui", "url": "https://ratatui.rs/", "content": "A <b>Rust</b> TUI", "engines": ["google"]},
            {"title": "Ratatui again", "url": "https://ratatui.rs", "content": "dup"},
            {"title": "", "url": "https://docs.rs/ratatui", "content": ""},
            {"title": "no url", "url": ""}
        ]});
        let hits = parse_searxng(&v);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].snippet, "A Rust TUI");
        assert_eq!(
            hits[1].title, "https://docs.rs/ratatui",
            "empty title -> url"
        );
    }

    #[test]
    fn keyed_backend_parsing() {
        let exa = json!({"results": [{"title": "T", "url": "https://a", "highlights": ["one", "two"], "text": "full"}]});
        assert_eq!(parse_exa(&exa)[0].snippet, "one … two");
        let exa2 = json!({"results": [{"title": "T", "url": "https://a", "text": "full text"}]});
        assert_eq!(parse_exa(&exa2)[0].snippet, "full text");
        let tav = json!({"results": [{"title": "T", "url": "https://b", "content": "c"}]});
        assert_eq!(parse_tavily(&tav)[0].url, "https://b");
        let br = json!({"web": {"results": [{"title": "<strong>T</strong>", "url": "https://c", "description": "d <strong>x</strong>"}]}});
        let h = &parse_brave(&br)[0];
        assert_eq!((h.title.as_str(), h.snippet.as_str()), ("T", "d x"));
    }

    #[test]
    fn formatting() {
        let hits = vec![Hit {
            title: "A".into(),
            url: "https://a".into(),
            snippet: "s".into(),
        }];
        let out = format_hits("q", "exa", &hits, 5, &["searxng: no results".into()]);
        assert!(out.starts_with("Search results for \"q\" (exa):"));
        assert!(out.contains("1. A\n   https://a\n   s"));
        assert!(out.contains("Earlier backends failed: searxng: no results"));
    }

    /// A SearXNG whose web engines are blocked; the news ones answer if `news`.
    async fn blocked_searxng(news: bool) -> WebConfig {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let asked_news = String::from_utf8_lossy(&buf[..n]).contains("categories=news");
                let body = if asked_news && news {
                    json!({"results": [{"title": "N", "url": "https://n", "content": "c"}]})
                } else {
                    json!({"results": [], "unresponsive_engines": [["duckduckgo", "CAPTCHA"]]})
                }
                .to_string();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                s.write_all((head + &body).as_bytes()).await.ok();
            }
        });
        WebConfig {
            searxng_url: url,
            search_backends: vec!["searxng".into()],
            ..WebConfig::default()
        }
    }

    #[tokio::test]
    async fn news_engines_answer_when_the_web_engines_are_blocked() {
        let cfg = blocked_searxng(true).await;
        let out = run_with(r#"{"query": "q"}"#, &cfg).await.unwrap();
        assert!(out.contains("(searxng, news only)"), "{out}");
        assert!(
            out.contains("https://n") && out.contains("duckduckgo CAPTCHA"),
            "{out}"
        );
        let cfg = blocked_searxng(false).await;
        let e = run_with(r#"{"query": "q"}"#, &cfg)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("searxng news: no results"), "{e}");
    }

    #[tokio::test]
    async fn unreachable_searxng_reports_failure() {
        // Port 9 (discard) is normally closed: connection refused quickly.
        let client = reqwest::Client::new();
        let cfg = WebConfig {
            searxng_url: "http://127.0.0.1:9".into(),
            ..WebConfig::default()
        };
        let err = searxng(&client, &cfg, "x", 3, None, None)
            .await
            .unwrap_err();
        assert!(!no_results(&err), "down, not empty");
        assert!(format!("{err:#}").contains("SearXNG at http://127.0.0.1:9"));
    }
}
