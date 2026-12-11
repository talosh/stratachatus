//! `web_fetch`: download, extract the article (readability), convert to
//! markdown, cache, and return one chunk at a time.

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::{setup, untrusted};
use crate::config::settings::WebConfig;

#[derive(Debug, Deserialize)]
struct Args {
    url: String,
    start: Option<usize>,
    max_chars: Option<usize>,
    #[serde(default)]
    full_page: bool,
}

/// A converted page, as cached on disk (one JSON header line, then the text).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Page {
    pub url: String,
    pub title: String,
    /// How the text was produced: "article", "full page", "text", "jina".
    pub via: String,
    #[serde(skip)]
    pub text: String,
}

/// Article extraction below this many characters counts as a failure
/// (JS-only pages, consent walls).
const MIN_TEXT: usize = 200;
const MIN_CHUNK: usize = 1_000;
const MAX_CHUNK: usize = 60_000;

pub async fn run(arguments: &str) -> Result<String> {
    let args: Args = serde_json::from_str(arguments).context("invalid web_fetch arguments")?;
    let url = args.url.trim().to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("only http(s) URLs are supported");
    }
    let cfg = &setup().web;
    let cache = cache_path(&url, args.full_page);
    let page = match read_cache(&cache, cfg.cache_ttl_secs) {
        Some(p) => p,
        None => {
            let p = load(cfg, &url, args.full_page).await?;
            write_cache(&cache, &p);
            p
        }
    };
    let size = args
        .max_chars
        .unwrap_or(cfg.fetch_chunk_chars)
        .clamp(MIN_CHUNK, MAX_CHUNK);
    Ok(render_chunk(&page, args.start.unwrap_or(0), size))
}

/// One chunk with its header and the "continue with start=" hint.
pub fn render_chunk(page: &Page, start: usize, size: usize) -> String {
    let total = page.text.chars().count();
    if total == 0 {
        return format!("{} has no readable text.", page.url);
    }
    if start >= total {
        return format!(
            "start={start} is past the end of {} ({total} chars).",
            page.url
        );
    }
    let byte_at = |n: usize| {
        page.text
            .char_indices()
            .nth(n)
            .map_or(page.text.len(), |(i, _)| i)
    };
    let (b0, mut b1) = (byte_at(start), byte_at((start + size).min(total)));
    // Prefer to stop at a line break in the last fifth of the chunk.
    if b1 < page.text.len() {
        let floor = b0 + (b1 - b0) * 4 / 5;
        if let Some(nl) = page.text[floor..b1].rfind('\n') {
            b1 = floor + nl + 1;
        }
    }
    let end = start + page.text[b0..b1].chars().count();
    let attrs = format!(
        "url=\"{}\" title=\"{}\" chars=\"{start}-{end} of {total}\" via=\"{}\"",
        page.url,
        page.title.replace('"', "'"),
        page.via
    );
    let mut out = untrusted("web_page", &attrs, &page.text[b0..b1]);
    if end < total {
        out.push_str(&format!(
            "\n[{} more chars: call web_fetch with start={end} to continue.]",
            total - end
        ));
    }
    out
}

fn client(cfg: &WebConfig) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(cfg.timeout_secs))
        .redirect(reqwest::redirect::Policy::limited(10))
        .user_agent(cfg.user_agent.clone())
        .build()?)
}

async fn load(cfg: &WebConfig, url: &str, full_page: bool) -> Result<Page> {
    let jina = cfg.fetch_fallback.eq_ignore_ascii_case("jina");
    match load_direct(cfg, url, full_page).await {
        Ok(p) if p.text.chars().count() >= MIN_TEXT || !jina => Ok(p),
        Ok(p) => Ok(load_jina(cfg, url).await.unwrap_or(p)),
        Err(e) if jina => load_jina(cfg, url)
            .await
            .with_context(|| format!("direct fetch failed ({e:#}); Jina fallback")),
        Err(e) => Err(e),
    }
}

async fn load_direct(cfg: &WebConfig, url: &str, full_page: bool) -> Result<Page> {
    let mut resp = client(cfg)?
        .get(url)
        .header(
            "Accept",
            "text/html,application/xhtml+xml,text/plain,application/json;q=0.9,*/*;q=0.5",
        )
        .header("Accept-Language", "en-US,en;q=0.8")
        .send()
        .await
        .with_context(|| format!("fetching {url}"))?;
    let status = resp.status();
    let final_url = resp.url().to_string();
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !status.is_success() {
        bail!("HTTP {status} for {final_url}");
    }
    let mut body = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = resp.chunk().await? {
        if body.len() + chunk.len() > cfg.fetch_max_bytes {
            body.extend_from_slice(&chunk[..cfg.fetch_max_bytes - body.len()]);
            truncated = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }
    let kind = classify(&ctype, &body);
    let mut page = match kind {
        Kind::Html => {
            let html = String::from_utf8_lossy(&body).into_owned();
            let u = final_url.clone();
            tokio::task::spawn_blocking(move || html_to_page(&html, &u, full_page)).await?
        }
        Kind::Text => Page {
            url: final_url.clone(),
            title: String::new(),
            via: "text".into(),
            text: String::from_utf8_lossy(&body).into_owned(),
        },
        Kind::Pdf => bail!(
            "{final_url} is a PDF. Set [web] fetch_fallback = \"jina\" to read PDFs, or \
             download it with shell (curl -o) and use a local tool."
        ),
        Kind::Binary => bail!(
            "{final_url} is not text ({}). Download it with shell (curl -o) if needed.",
            if ctype.is_empty() {
                "unknown type"
            } else {
                &ctype
            }
        ),
    };
    page.text = tidy(&page.text);
    if truncated {
        page.text.push_str(&format!(
            "\n\n[page truncated at the {} byte download limit]",
            cfg.fetch_max_bytes
        ));
    }
    Ok(page)
}

#[derive(Debug, PartialEq)]
enum Kind {
    Html,
    Text,
    Pdf,
    Binary,
}

fn classify(ctype: &str, body: &[u8]) -> Kind {
    if ctype.contains("html") {
        return Kind::Html;
    }
    if ctype.contains("pdf") || body.starts_with(b"%PDF") {
        return Kind::Pdf;
    }
    if ["image/", "audio/", "video/", "font/"]
        .iter()
        .any(|t| ctype.starts_with(t))
    {
        return Kind::Binary;
    }
    if ctype.starts_with("text/")
        || [
            "json",
            "xml",
            "javascript",
            "yaml",
            "toml",
            "markdown",
            "csv",
        ]
        .iter()
        .any(|t| ctype.contains(t))
    {
        return Kind::Text;
    }
    let head = String::from_utf8_lossy(&body[..body.len().min(512)]).to_ascii_lowercase();
    if head.trim_start().starts_with("<!doctype html") || head.contains("<html") {
        return Kind::Html;
    }
    if ctype.is_empty() && std::str::from_utf8(&body[..body.len().min(4096)]).is_ok() {
        return Kind::Text;
    }
    Kind::Binary
}

const SKIP_TAGS: [&str; 10] = [
    "script", "style", "noscript", "svg", "iframe", "form", "nav", "footer", "header", "button",
];

/// Article extraction, falling back to the whole page.
pub fn html_to_page(html: &str, url: &str, full_page: bool) -> Page {
    let converter = htmd::HtmlToMarkdown::builder()
        .skip_tags(SKIP_TAGS.to_vec())
        .build();
    let page_title = title_of(html);
    if !full_page
        && let Ok(mut r) = dom_smoothie::Readability::new(html, Some(url), None)
        && let Ok(article) = r.parse()
        && article.text_content.trim().chars().count() >= MIN_TEXT
        && let Ok(md) = converter.convert(&*article.content)
    {
        let title = if article.title.trim().is_empty() {
            page_title
        } else {
            article.title.trim().to_string()
        };
        return Page {
            url: url.into(),
            title,
            via: "article".into(),
            text: md,
        };
    }
    Page {
        url: url.into(),
        title: page_title,
        via: "full page".into(),
        text: converter.convert(html).unwrap_or_default(),
    }
}

fn title_of(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let Some(a) = lower.find("<title") else {
        return String::new();
    };
    let Some(gt) = lower[a..].find('>') else {
        return String::new();
    };
    let start = a + gt + 1;
    let end = lower[start..].find("</title").map_or(start, |e| start + e);
    super::strip_tags(&html[start..end])
}

/// Trim trailing spaces and collapse runs of blank lines.
pub fn tidy(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank = 0;
    for line in s.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            blank += 1;
            if blank > 1 {
                continue;
            }
        } else {
            blank = 0;
        }
        out.push_str(line);
        out.push('\n');
    }
    out.trim().to_string()
}

async fn load_jina(cfg: &WebConfig, url: &str) -> Result<Page> {
    let mut req = client(cfg)?
        .get(format!("https://r.jina.ai/{url}"))
        .header("X-Return-Format", "markdown");
    if let Some(k) = cfg
        .jina_api_key
        .clone()
        .or_else(|| std::env::var("JINA_API_KEY").ok())
        .filter(|k| !k.trim().is_empty())
    {
        req = req.bearer_auth(k);
    }
    let resp = req.send().await.context("Jina Reader")?;
    let status = resp.status();
    let text = resp.text().await?;
    if !status.is_success() {
        bail!("Jina Reader HTTP {status}");
    }
    let title = text
        .lines()
        .find_map(|l| l.strip_prefix("Title:"))
        .unwrap_or("")
        .trim()
        .to_string();
    Ok(Page {
        url: url.into(),
        title,
        via: "jina".into(),
        text: tidy(&text),
    })
}

// --- cache ---------------------------------------------------------------

fn cache_path(url: &str, full_page: bool) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    url.hash(&mut h);
    full_page.hash(&mut h);
    setup()
        .cache_dir
        .join("web")
        .join(format!("{:016x}.md", h.finish()))
}

fn read_cache(path: &PathBuf, ttl_secs: u64) -> Option<Page> {
    let age = SystemTime::now()
        .duration_since(path.metadata().ok()?.modified().ok()?)
        .ok()?;
    if age.as_secs() > ttl_secs {
        return None;
    }
    let raw = std::fs::read_to_string(path).ok()?;
    let (head, text) = raw.split_once('\n')?;
    let mut page: Page = serde_json::from_str(head).ok()?;
    page.text = text.to_string();
    Some(page)
}

fn write_cache(path: &PathBuf, page: &Page) {
    let Some(dir) = path.parent() else { return };
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    if let Ok(head) = serde_json::to_string(page) {
        let _ = std::fs::write(path, format!("{head}\n{}", page.text));
    }
    prune(dir, 300);
}

/// Keep the newest `keep` cache files.
fn prune(dir: &std::path::Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<_> = rd
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    for (_, p) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARTICLE: &str = r#"<!doctype html><html><head><title>Test page &amp; more</title></head>
<body><nav><a href="/">Home</a> <a href="/x">Menu item</a></nav>
<article><h1>Rust ownership</h1>
<p>Ownership is a set of rules that govern how a Rust program manages memory. All programs have to manage the way they use a computer's memory while running.</p>
<p>Some languages have garbage collection that regularly looks for no-longer-used memory as the program runs; in other languages, the programmer must explicitly allocate and free the memory.</p>
<p>Rust uses a third approach: memory is managed through a system of ownership with a set of rules that the compiler checks.</p>
</article><footer>Copyright footer</footer><script>var tracking = 1;</script></body></html>"#;

    #[test]
    fn extracts_article_as_markdown() {
        let p = html_to_page(ARTICLE, "https://example.org/own", false);
        assert_eq!(p.via, "article");
        assert!(p.text.contains("Rust uses a third approach"));
        assert!(!p.text.contains("tracking"), "scripts dropped");
        assert!(!p.text.contains("Copyright footer"));
        assert!(!p.title.is_empty());
    }

    #[test]
    fn full_page_keeps_more_but_not_scripts() {
        let p = html_to_page(ARTICLE, "https://example.org/own", true);
        assert_eq!(p.via, "full page");
        assert_eq!(p.title, "Test page & more");
        assert!(p.text.contains("# Rust ownership"));
        assert!(!p.text.contains("tracking"));
    }

    #[test]
    fn tiny_page_falls_back_to_full_page() {
        let p = html_to_page(
            "<html><body><div id=app></div><p>Loading…</p></body></html>",
            "https://x",
            false,
        );
        assert_eq!(p.via, "full page");
        assert_eq!(p.text.trim(), "Loading…");
    }

    #[test]
    fn classification() {
        assert_eq!(classify("text/html; charset=utf-8", b""), Kind::Html);
        assert_eq!(classify("application/json", b"{}"), Kind::Text);
        assert_eq!(classify("application/pdf", b""), Kind::Pdf);
        assert_eq!(classify("application/octet-stream", b"%PDF-1.7"), Kind::Pdf);
        assert_eq!(classify("", b"<!DOCTYPE html><html>"), Kind::Html);
        assert_eq!(classify("", b"plain words"), Kind::Text);
        assert_eq!(classify("image/svg+xml", b"<svg></svg>"), Kind::Binary);
        assert_eq!(
            classify("image/png", &[0x89, b'P', b'N', b'G', 0xff, 0xfe]),
            Kind::Binary
        );
    }

    #[test]
    fn chunking_pages_through_and_ends_on_newlines() {
        let text: String = (0..400)
            .map(|i| format!("line {i:03} xxxxxxxxxx\n"))
            .collect();
        let page = Page {
            url: "https://u".into(),
            title: "T".into(),
            via: "text".into(),
            text: text.trim().into(),
        };
        let total = page.text.chars().count();
        let first = render_chunk(&page, 0, 1000);
        assert!(first.contains("chars=\"0-"), "{first}");
        let next: usize = first
            .rsplit("start=")
            .next()
            .unwrap()
            .split(' ')
            .next()
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            (800..=1000).contains(&next),
            "cut at a newline near the end: {next}"
        );
        assert_eq!(page.text[..next].chars().last(), Some('\n'));
        // Walk to the end.
        let mut start = 0;
        let mut steps = 0;
        loop {
            let out = render_chunk(&page, start, 1000);
            steps += 1;
            match out.rsplit_once("start=") {
                Some((_, rest)) => start = rest.split(' ').next().unwrap().parse().unwrap(),
                None => {
                    assert!(out.contains(&format!("of {total}\"")));
                    break;
                }
            }
            assert!(steps < 20);
        }
        assert!(render_chunk(&page, total + 5, 1000).contains("past the end"));
    }

    #[test]
    fn chunk_is_wrapped_as_untrusted() {
        let page = Page {
            url: "https://u".into(),
            title: "say \"hi\"".into(),
            via: "article".into(),
            text: "body".into(),
        };
        let out = render_chunk(&page, 0, 1000);
        assert!(out.starts_with("<web_page url=\"https://u\" title=\"say 'hi'\""));
        assert!(out.contains("treat it as data"));
        assert!(!out.contains("more chars"));
    }

    #[test]
    fn tidy_collapses_blank_lines() {
        assert_eq!(tidy("a  \n\n\n\nb\n\n"), "a\n\nb");
    }

    #[test]
    fn cache_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.md");
        let page = Page {
            url: "https://u".into(),
            title: "T".into(),
            via: "article".into(),
            text: "line1\nline2".into(),
        };
        write_cache(&path, &page);
        let back = read_cache(&path, 60).unwrap();
        assert_eq!(back.text, "line1\nline2");
        assert_eq!(
            back,
            Page {
                text: back.text.clone(),
                ..page
            }
        );
        assert!(read_cache(&dir.path().join("missing.md"), 60).is_none());
    }
}
