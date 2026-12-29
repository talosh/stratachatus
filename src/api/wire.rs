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
    /// When the server no longer holds the base: fail with [`CARRY_OVER`]
    /// (the app carries a checkpoint over) instead of sending the whole.
    pub carry_on_lost: bool,
}

/// The error a request ends with when its base is gone and a checkpoint may
/// stand in for it (`WireHistory::carry_on_lost`).
pub const CARRY_OVER: &str = "chatus: the server does not hold this chat's compaction";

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
    /// `prefix_sig` of the messages it stands for.
    pub fn prefix(&self) -> u64 {
        prefix_sig(self.sigs.iter().copied())
    }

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
    carry: Option<Carry>,
}

/// A checkpoint's memory standing in for the first messages of the chat
/// (all but the system message, up to `from`): what a server that does not
/// hold the chat's compaction is sent, so it has a few thousand tokens to
/// read instead of the whole history. Saved with the chat.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SavedCarry {
    /// The compaction it came from.
    pub key: String,
    /// The first message of the conversation sent after the memory.
    pub from: usize,
    pub memory: Vec<Message>,
}

struct Carry {
    saved: SavedCarry,
    wires: Vec<Wire>,
}

impl WireCache {
    /// The wire form of `messages` (whose IDs are `ids`), reusing what was
    /// encoded before. Entries for messages no longer present are dropped.
    pub fn build(&mut self, ids: &[u64], messages: &[Message]) -> WireHistory {
        debug_assert_eq!(ids.len(), messages.len());
        let head = head_len(messages);
        let carry = self
            .carry
            .as_ref()
            .filter(|c| c.saved.from >= head && c.saved.from <= messages.len());
        let mut next = HashMap::with_capacity(ids.len());
        let mut out = Vec::with_capacity(ids.len());
        for (i, (id, m)) in ids.iter().zip(messages).enumerate() {
            if let Some(c) = carry {
                if i == head {
                    out.extend(c.wires.iter().cloned());
                }
                if i >= head && i < c.saved.from {
                    continue;
                }
            }
            let w = self.map.remove(id).unwrap_or_else(|| encode(m));
            next.insert(*id, w.clone());
            out.push(w);
        }
        if let Some(c) = carry
            && head == messages.len()
        {
            out.extend(c.wires.iter().cloned());
        }
        self.map = next;
        WireHistory {
            messages: out.into(),
            base: self.base.clone(),
            carry_on_lost: false,
        }
    }

    /// Send `saved`'s memory in place of the conversation before
    /// `saved.from` (the system message stays), from the next request on.
    /// The base goes: it was the old server's (or the old list's).
    pub fn carry(&mut self, saved: SavedCarry) {
        let wires = saved.memory.iter().map(encode).collect();
        self.carry = Some(Carry { saved, wires });
        *self.base.lock().unwrap() = None;
    }

    pub fn carried(&self) -> Option<&SavedCarry> {
        self.carry.as_ref().map(|c| &c.saved)
    }

    /// The conversation index of wire message `k` (the first `k` of a
    /// request stand for the conversation before it). None inside the
    /// carried memory.
    pub fn conversation_index(&self, k: usize, messages: &[Message]) -> Option<usize> {
        let Some(c) = &self.carry else {
            return Some(k);
        };
        let head = head_len(messages);
        if k <= head {
            return Some(k);
        }
        let past = k - head;
        (past >= c.wires.len()).then(|| c.saved.from + (past - c.wires.len()))
    }

    /// The first `k` wire messages as one signature: what a checkpoint is
    /// checked against before it is carried over.
    pub fn prefix_of(wire: &WireHistory, k: usize) -> Option<u64> {
        (k <= wire.messages.len()).then(|| prefix_sig(wire.messages[..k].iter().map(|m| m.sig)))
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

    /// Back to no base and nothing carried over (a new conversation).
    pub fn forget(&mut self) {
        *self.base.lock().unwrap() = None;
        self.carry = None;
    }

    #[cfg(test)]
    fn cached(&self) -> usize {
        self.map.len()
    }
}

/// The messages that stay ahead of carried-over memory: the system message.
fn head_len(messages: &[Message]) -> usize {
    usize::from(messages.first().is_some_and(|m| m.role == "system"))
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

    #[test]
    fn carried_memory_stands_in_for_the_start_of_the_chat() {
        let mut ms = vec![msg("system", "sys")];
        for i in 0..8 {
            ms.push(msg(["user", "assistant"][i % 2], &format!("m{i}")));
        }
        let ids: Vec<u64> = (1..=ms.len() as u64).collect();
        let mut cache = WireCache::default();
        let first = cache.build(&ids, &ms);
        first.learn(
            "u",
            &format!("compacted; replaced=4; prompt=9; base={}", "a".repeat(64)),
        );
        cache.carry(SavedCarry {
            key: "a".repeat(64),
            from: 6,
            memory: vec![msg("user", "memory")],
        });
        assert!(cache.base().is_none(), "the old base goes");
        let wire = cache.build(&ids, &ms);
        let texts: Vec<String> = wire
            .messages
            .iter()
            .map(|w| {
                serde_json::from_str::<Value>(w).unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(texts, ["sys", "memory", "m5", "m6", "m7"]);
        // a reply's base counts sent messages: 3 of them end at m5
        assert_eq!(cache.conversation_index(3, &ms), Some(7));
        assert_eq!(cache.conversation_index(2, &ms), Some(6));
        assert_eq!(cache.conversation_index(1, &ms), Some(1));
        assert_eq!(
            WireCache::prefix_of(&wire, 3),
            WireCache::prefix_of(&cache.build(&ids, &ms), 3),
            "the same for the same list"
        );
        assert_eq!(WireCache::prefix_of(&wire, 9), None);
        cache.forget();
        assert!(cache.carried().is_none());
        assert_eq!(cache.build(&ids, &ms).messages.len(), 9);
    }
}
