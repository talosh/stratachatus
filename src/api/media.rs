//! Pictures from tools (an MCP `image` content item, e.g. ikuri's `vision_frame` webcam grab) for vision servers.
//!
//! A picture is kept out of the history: it is written once to `~/.cache/chatus/media/<hash>.dataurl` (its
//! `data:<mime>;base64,...` URL) and the tool's text carries a marker line `[[chatus-image:<path>]]`. When a request is
//! sent, a message whose text has markers becomes an OpenAI content array: the text without the markers, then one
//! `image_url` part per picture. Sessions stay small, and every later turn re-sends the same bytes, so a server that
//! caches pictures by content (strata) reuses its encode and prompt cache.
use anyhow::Result;
use serde_json::{Value, json};
use std::path::PathBuf;

pub const MARK: &str = "[[chatus-image:";
const END: &str = "]]";
/// Pictures a message may carry (strata's reader takes ~1,000 tokens per 1080p frame).
const MAX_PER_MESSAGE: usize = 4;
const IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

fn media_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("chatus")
        .join("media")
}

/// FNV-1a: the file name of a picture (same bytes, same file)
fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    })
}

/// Stores one picture (base64 `data`, `mime`) and returns the marker line for the tool's text.
pub fn save(data: &str, mime: &str) -> Result<String> {
    if !IMAGE_MIMES.contains(&mime) {
        anyhow::bail!("unsupported picture type {mime}");
    }
    if data.is_empty()
        || !data
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=\r\n".contains(&b))
    {
        anyhow::bail!("picture data is not base64");
    }
    let url = format!("data:{mime};base64,{}", data.replace(['\r', '\n'], ""));
    let dir = media_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{:016x}.dataurl", fnv(&url)));
    if !path.exists() {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &url)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(format!("{MARK}{}{END}", path.display()))
}

/// The text without marker lines, and the marked paths in order.
fn split(text: &str) -> (String, Vec<String>) {
    let mut paths = vec![];
    let mut rest = String::with_capacity(text.len());
    let mut s = text;
    while let Some(i) = s.find(MARK) {
        let Some(j) = s[i + MARK.len()..].find(END) else {
            break;
        };
        rest.push_str(&s[..i]);
        paths.push(s[i + MARK.len()..i + MARK.len() + j].to_string());
        s = &s[i + MARK.len() + j + END.len()..];
    }
    rest.push_str(s);
    (rest.trim_end().to_string(), paths)
}

/// Rewrites the request body's marked messages (user and tool) into content arrays with `image_url` parts. A picture
/// whose file is gone (a cleaned cache) becomes a short note, so the conversation still goes on.
pub fn expand(body: &mut Value) {
    let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for m in msgs {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "tool" && role != "user" {
            continue;
        }
        let Some(text) = m.get("content").and_then(Value::as_str) else {
            continue;
        };
        if !text.contains(MARK) {
            continue;
        }
        let (mut text, paths) = split(text);
        let mut parts = vec![];
        for p in paths.iter().take(MAX_PER_MESSAGE) {
            let ok = p.ends_with(".dataurl")
                && PathBuf::from(p).starts_with(media_dir())
                && !p.contains("..");
            match std::fs::read_to_string(p) {
                Ok(url) if ok && url.starts_with("data:image/") => {
                    parts.push(json!({"type": "image_url", "image_url": {"url": url}}))
                }
                _ => text.push_str("\n(a picture from this tool result is no longer available)"),
            }
        }
        if paths.len() > MAX_PER_MESSAGE {
            text.push_str(&format!(
                "\n({} more pictures not sent)",
                paths.len() - MAX_PER_MESSAGE
            ));
        }
        if text.is_empty() {
            text.push_str("(picture)");
        }
        parts.insert(0, json!({"type": "text", "text": text}));
        m["content"] = Value::Array(parts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_expand_round_trip() {
        let mark = save("iVBORw0KGgo=", "image/png").unwrap();
        assert!(mark.starts_with(MARK) && mark.ends_with(END));
        let mut body = json!({"messages": [
            {"role": "system", "content": format!("x {mark}")},
            {"role": "tool", "tool_call_id": "1", "content": format!("{{\"w\":640}}\n{mark}")},
            {"role": "assistant", "content": "plain"}]});
        expand(&mut body);
        let m = &body["messages"];
        assert!(
            m[0]["content"].is_string(),
            "system text is never rewritten"
        );
        let parts = m[1]["content"].as_array().unwrap();
        assert_eq!(parts[0]["text"], "{\"w\":640}");
        assert_eq!(
            parts[1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
        assert_eq!(m[2]["content"], "plain");
    }

    #[test]
    fn missing_or_foreign_file_is_a_note() {
        let mut body =
            json!({"messages": [{"role": "tool", "content": "r [[chatus-image:/etc/passwd]]"}]});
        expand(&mut body);
        let parts = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert!(
            parts[0]["text"]
                .as_str()
                .unwrap()
                .contains("no longer available")
        );
    }

    #[test]
    fn rejects_bad_input() {
        assert!(save("abc", "image/svg+xml").is_err());
        assert!(save("not base64!", "image/png").is_err());
    }
}
