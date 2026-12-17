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
/// What one picture is counted as in the context estimate.
const TOKENS_PER_PICTURE: u64 = 1000;
/// No picture file is read beyond this.
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/webp", "image/gif"];

pub fn media_dir() -> PathBuf {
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
    if path.exists() {
        // Housekeeping goes by age: a picture that came again is in use.
        if let Ok(f) = std::fs::File::options().append(true).open(&path) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    } else {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, &url)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(format!("{MARK}{}{END}", path.display()))
}

/// The path in a marker line as [`save`] writes it: alone on its line, naming a file in the media dir.
fn marked_path(line: &str) -> Option<&str> {
    let path = line.trim().strip_prefix(MARK)?.strip_suffix(END)?;
    let p = std::path::Path::new(path);
    (path.ends_with(".dataurl") && p.parent() == Some(media_dir().as_path())).then_some(path)
}

/// The text without marker lines, and the marked paths in order. Anything else that looks like a marker is text.
fn split(text: &str) -> (String, Vec<String>) {
    let mut paths = vec![];
    let mut rest = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        match marked_path(line) {
            Some(p) => paths.push(p.to_string()),
            None => rest.push_str(line),
        }
    }
    if paths.is_empty() {
        (rest, paths)
    } else {
        (rest.trim_end().to_string(), paths)
    }
}

/// What the pictures of a message add to its size in tokens.
pub fn est_tokens(role: &str, text: &str) -> u64 {
    if !matches!(role, "tool" | "user") || !text.contains(MARK) {
        return 0;
    }
    let n = text.lines().filter_map(marked_path).count();
    n.min(MAX_PER_MESSAGE) as u64 * TOKENS_PER_PICTURE
}

fn read_picture(path: &str) -> Option<String> {
    // Looked at before it is opened: not a link, a pipe or a device.
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let url = std::fs::read_to_string(path).ok()?;
    url.starts_with("data:image/").then_some(url)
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
        if paths.is_empty() {
            continue;
        }
        let mut parts = vec![];
        for p in paths.iter().take(MAX_PER_MESSAGE) {
            match read_picture(p) {
                Some(url) => parts.push(json!({"type": "image_url", "image_url": {"url": url}})),
                None => text.push_str("\n(a picture from this tool result is no longer available)"),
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
        let foreign = "r\n[[chatus-image:/etc/passwd]]";
        let mut body = json!({"messages": [{"role": "tool", "content": foreign}]});
        expand(&mut body);
        assert_eq!(body["messages"][0]["content"], foreign);
        let gone = media_dir().join("no-such-picture.dataurl");
        let mut body = json!({"messages": [
            {"role": "tool", "content": format!("r\n{MARK}{}{END}", gone.display())}]});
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

    #[cfg(unix)]
    #[test]
    fn a_marked_path_outside_the_media_dir_is_never_opened() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("x.dataurl");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: a valid C string; opening a FIFO nobody writes to blocks.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let text = format!("{MARK}{}{END}", fifo.display());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            expand(&mut json!({"messages": [{"role": "tool", "content": text}]}));
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_secs(3))
            .expect("expand opened the file");
    }

    #[test]
    fn text_that_mentions_the_marker_is_left_alone() {
        let text = "pub const MARK: &str = \"[[chatus-image:\";\nfn kept() {}\nlet a = b[c[0]];";
        let mut body = json!({"messages": [{"role": "tool", "content": text}]});
        expand(&mut body);
        assert_eq!(body["messages"][0]["content"], text);
    }

    #[test]
    fn a_picture_counts_towards_the_context() {
        let mark = save("iVBORw0KGgo=", "image/png").unwrap();
        let message = |role: &str| crate::api::types::Message {
            role: role.into(),
            content: Some(mark.clone()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        };
        assert!(crate::compact::est_tokens(&message("tool")) >= 1000);
        assert!(crate::compact::est_tokens(&message("assistant")) < 200);
    }

    #[test]
    fn rejects_bad_input() {
        assert!(save("abc", "image/svg+xml").is_err());
        assert!(save("not base64!", "image/png").is_err());
    }
}
