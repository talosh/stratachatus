//! The main conversation in wire form, cached by message ID.
//!
//! A long chat sends tens of thousands of messages with every request (a
//! seamless server needs them all to recognise the conversation). Cloning
//! them, turning them into a `serde_json::Value` tree, expanding pictures
//! and serializing again took ~450 ms per request on a 28,000-message chat,
//! before a byte went out. Messages never change in place: an edit gives a
//! message a new ID (`compression_ledger::History`). So each message is
//! encoded once, pictures included, and a request is assembled from the
//! cached pieces: the work is proportional to what is new.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::api::types::Message;

/// One message's JSON, as it goes in `messages`, and a signature of what the
/// server's hash of the message covers: everything but its thinking.
#[derive(Clone, Debug)]
pub struct Wire {
    json: Arc<str>,
    sig: u64,
}

impl std::ops::Deref for Wire {
    type Target = str;
    fn deref(&self) -> &str {
        &self.json
    }
}

/// The server's compacted form of a conversation's first `k` messages
/// (`strata_base`): requests to `url` may leave those messages out.
#[derive(Clone, Debug, PartialEq)]
pub struct Base {
    url: String,
    pub key: String,
    pub k: usize,
    sigs: Vec<u64>,
}

/// The whole main conversation for one request, and the place where the base
/// lives that its replies bring and its successors use.
#[derive(Clone, Debug)]
pub struct WireHistory {
    pub messages: Arc<[Wire]>,
    base: Arc<Mutex<Option<Base>>>,
}

impl WireHistory {
    /// The base this request may use: from this server, and its first `k`
    /// messages are still what the server saw. Whatever changed them (an
    /// edit, a retry, our own compaction, another conversation) shows here.
    pub fn base_for(&self, url: &str) -> Option<Base> {
        let base = self.base.lock().unwrap().clone()?;
        let fits = base.url == url
            && base.k < self.messages.len()
            && base
                .sigs
                .iter()
                .zip(self.messages.iter())
                .all(|(sig, m)| *sig == m.sig);
        fits.then_some(base)
    }

    /// Keep the base a reply's `X-Strata-Seamless` header names, if any.
    pub fn learn(&self, url: &str, header: &str) {
        let Some((k, key)) = parse_base(header) else {
            return;
        };
        if k > self.messages.len() {
            return;
        }
        *self.base.lock().unwrap() = Some(Base {
            url: url.into(),
            key,
            k,
            sigs: self.messages[..k].iter().map(|m| m.sig).collect(),
        });
    }

    pub fn forget(&self) {
        *self.base.lock().unwrap() = None;
    }
}

impl Base {
    pub fn saved(&self) -> SavedBase {
        SavedBase {
            url: self.url.clone(),
            key: self.key.clone(),
            k: self.k,
            prefix: prefix_sig(self.sigs.iter().copied()),
        }
    }
}

/// `compacted; replaced=K; prompt=N; base=<64 hex digits>[; job=...]` -> (K, key).
pub fn parse_base(header: &str) -> Option<(usize, String)> {
    let field = |name: &str| {
        header
            .split(';')
            .find_map(|part| part.trim().strip_prefix(name))
    };
    let k = field("replaced=")?.parse().ok().filter(|k| *k > 0)?;
    let key = field("base=")?;
    (key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())).then(|| (k, key.to_string()))
}

#[derive(Default)]
pub struct WireCache {
    map: HashMap<u64, Wire>,
    base: Arc<Mutex<Option<Base>>>,
}

impl WireCache {
    /// The wire form of `messages` (whose IDs are `ids`), reusing what was
    /// encoded before. Entries for messages no longer present are dropped.
    pub fn build(&mut self, ids: &[u64], messages: &[Message]) -> WireHistory {
        debug_assert_eq!(ids.len(), messages.len());
        let mut next = HashMap::with_capacity(ids.len());
        let mut out = Vec::with_capacity(ids.len());
        for (id, m) in ids.iter().zip(messages) {
            let w = self.map.remove(id).unwrap_or_else(|| encode(m));
            next.insert(*id, w.clone());
            out.push(w);
        }
        self.map = next;
        WireHistory {
            messages: out.into(),
            base: self.base.clone(),
        }
    }

    /// The base the last replies named, if any.
    pub fn base(&self) -> Option<Base> {
        self.base.lock().unwrap().clone()
    }

    /// Take a saved base back if the restored messages it stands for are the
    /// ones it was learnt on. Encodes the conversation (the first request
    /// would anyway). Whether it was taken.
    pub fn restore(&mut self, saved: SavedBase, ids: &[u64], messages: &[Message]) -> bool {
        let wire = self.build(ids, messages);
        if saved.k == 0 || saved.k > wire.messages.len() {
            return false;
        }
        let sigs: Vec<u64> = wire.messages[..saved.k].iter().map(|m| m.sig).collect();
        if prefix_sig(sigs.iter().copied()) != saved.prefix {
            return false;
        }
        *self.base.lock().unwrap() = Some(Base {
            url: saved.url,
            key: saved.key,
            k: saved.k,
            sigs,
        });
        true
    }

    /// Back to no base (a new conversation).
    pub fn forget(&self) {
        *self.base.lock().unwrap() = None;
    }

    #[cfg(test)]
    fn cached(&self) -> usize {
        self.map.len()
    }
}

/// A message as the request carries it: pictures it marks become
/// `image_url` parts (see `crate::api::media`).
pub fn encode(m: &Message) -> Wire {
    let mut body = serde_json::json!({ "messages": [m] });
    crate::api::media::expand(&mut body);
    let mut one = body
        .get("messages")
        .and_then(|v| v.get(0))
        .cloned()
        .unwrap_or(Value::Null);
    let json = serde_json::to_string(&one).unwrap_or_else(|_| "null".into());
    // The server's hash of a message leaves its thinking out, so dropping old
    // thinking (which happens every turn) must not cost the base.
    if let Some(o) = one.as_object_mut() {
        o.remove("reasoning_content");
    }
    Wire {
        json: json.into(),
        sig: fnv1a(FNV_OFFSET, one.to_string().as_bytes()),
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// FNV-1a: the same in every build, so a base saved with the chat can be
/// checked after an update (std's hasher may change between Rust releases).
fn fnv1a(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// One signature for the first messages a base stands for.
fn prefix_sig(sigs: impl Iterator<Item = u64>) -> u64 {
    sigs.fold(FNV_OFFSET, |h, s| fnv1a(h, &s.to_le_bytes()))
}

/// A base as it is saved with the chat: `chatus -c` sends only what follows
/// it, if the restored messages it stands for are still the same.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SavedBase {
    pub url: String,
    pub key: String,
    pub k: usize,
    /// `prefix_sig` of the first `k` messages.
    pub prefix: u64,
}

/// The request body as bytes: `body` (without `messages`) with `wire`
/// spliced in as its `messages`. Key order does not matter in JSON.
pub fn splice(mut body: Value, wire: &[Wire]) -> serde_json::Result<Vec<u8>> {
    if let Some(o) = body.as_object_mut() {
        o.remove("messages");
    }
    let rest = serde_json::to_string(&body)?;
    let size = rest.len() + wire.iter().map(|w| w.len() + 1).sum::<usize>() + 16;
    let mut out = Vec::with_capacity(size);
    out.extend_from_slice(b"{\"messages\":[");
    for (i, w) in wire.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(w.as_bytes());
    }
    out.push(b']');
    // `rest` is "{}" or "{...}": its fields follow ours.
    let inner = rest
        .strip_prefix('{')
        .and_then(|r| r.strip_suffix('}'))
        .unwrap_or("");
    if !inner.is_empty() {
        out.push(b',');
        out.extend_from_slice(inner.as_bytes());
    }
    out.push(b'}');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, text: &str) -> Message {
        Message {
            role: role.into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    #[test]
    fn the_spliced_body_equals_the_plain_one() {
        let ms = vec![msg("system", "be brief"), msg("user", "hi \"there\"\n")];
        let mut cache = WireCache::default();
        let wire = cache.build(&[1, 2], &ms);
        let body = serde_json::json!({"model": "m", "stream": true, "messages": []});
        let bytes = splice(body, &wire.messages).unwrap();
        let got: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            got,
            serde_json::json!({"model": "m", "stream": true, "messages": ms})
        );
        // An empty rest, and no messages.
        let v: Value =
            serde_json::from_slice(&splice(serde_json::json!({}), &[]).unwrap()).unwrap();
        assert_eq!(v, serde_json::json!({"messages": []}));
    }

    #[test]
    fn messages_are_encoded_once_and_forgotten_when_gone() {
        let mut cache = WireCache::default();
        let a = cache.build(&[1, 2], &[msg("user", "a"), msg("assistant", "b")]);
        let (a, b0) = (a.messages, &mut cache);
        // ID 2 replaced by 3 (an edit), ID 4 new: 1 is reused as it was.
        let b = b0.build(
            &[1, 3, 4],
            &[
                msg("user", "IGNORED"),
                msg("assistant", "c"),
                msg("user", "d"),
            ],
        );
        let b = b.messages;
        assert!(
            Arc::ptr_eq(&a[0].json, &b[0].json),
            "reused, not encoded again"
        );
        assert!(b[1].contains("\"c\"") && b[2].contains("\"d\""));
        assert_eq!(cache.cached(), 3);
    }

    const KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn the_header_names_a_base() {
        let h = format!("compacted; replaced=300; prompt=6000; base={KEY}; job=reading");
        assert_eq!(parse_base(&h), Some((300, KEY.to_string())));
        for none in [
            "on",
            "on; job=waiting",
            "compacted; replaced=300; prompt=6000",
            "compacted; replaced=0; prompt=1; base=ab",
            "compacted; replaced=3; prompt=1; base=ab",
        ] {
            assert_eq!(parse_base(none), None, "{none}");
        }
    }

    #[test]
    fn a_base_holds_while_the_messages_it_replaces_are_the_same() {
        let mut cache = WireCache::default();
        let mut ms = vec![msg("system", "s"), msg("user", "a"), msg("assistant", "b")];
        ms[2].reasoning_content = Some("a thought".into());
        let header = format!("compacted; replaced=3; prompt=9; base={KEY}");
        let first = cache.build(&[1, 2, 3], &ms);
        first.learn("u", &header);
        assert_eq!(first.base_for("u"), None, "nothing would be left to send");
        ms.push(msg("user", "c"));
        let next = cache.build(&[1, 2, 3, 4], &ms);
        assert_eq!(next.base_for("u").map(|b| b.k), Some(3));
        assert_eq!(next.base_for("another server"), None);
        // Old thinking dropped: a new ID, but the same message to the server.
        ms[2].reasoning_content = None;
        assert!(cache.build(&[1, 2, 5, 4], &ms).base_for("u").is_some());
        // An edit, a removed message, another conversation: not the same.
        ms[1].content = Some("edited".into());
        assert_eq!(cache.build(&[1, 6, 5, 4], &ms).base_for("u"), None);
        ms.remove(1);
        ms.push(msg("user", "d"));
        assert_eq!(cache.build(&[1, 5, 4, 7], &ms).base_for("u"), None);
        // A header without a base changes nothing; `forget` does.
        next.learn("u", "on; job=waiting");
        assert!(next.base_for("u").is_some());
        next.forget();
        assert_eq!(next.base_for("u"), None);
    }

    #[test]
    fn a_saved_base_comes_back_only_onto_the_same_messages() {
        let mut ms = vec![msg("system", "s"), msg("user", "a"), msg("assistant", "b")];
        let mut cache = WireCache::default();
        let first = cache.build(&[1, 2, 3], &ms);
        first.learn("u", &format!("compacted; replaced=2; prompt=9; base={KEY}"));
        let saved = cache.base().unwrap().saved();
        // a restart: a new cache, the messages read back from disk
        let mut again = WireCache::default();
        assert!(again.restore(saved.clone(), &[7, 8, 9], &ms));
        ms.push(msg("user", "c"));
        let next = again.build(&[7, 8, 9, 10], &ms);
        assert_eq!(
            next.base_for("u").map(|b| (b.k, b.key)),
            Some((2, KEY.into()))
        );
        // the messages it stands for differ: not taken
        ms[1].content = Some("other".into());
        let mut other = WireCache::default();
        assert!(!other.restore(saved.clone(), &[7, 8, 9, 10], &ms));
        assert!(other.base().is_none());
        // fewer messages than it stands for
        assert!(!WireCache::default().restore(saved, &[1], &ms[..1]));
        // the signature is the same in every build
        assert_eq!(fnv1a(FNV_OFFSET, b"a"), 0xaf63_dc4c_8601_ec8c);
    }
}
