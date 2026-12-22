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
use std::sync::Arc;

use serde_json::Value;

use crate::api::types::Message;

/// One message's JSON, as it goes in `messages`.
pub type Wire = Arc<str>;

#[derive(Default)]
pub struct WireCache {
    map: HashMap<u64, Wire>,
}

impl WireCache {
    /// The wire form of `messages` (whose IDs are `ids`), reusing what was
    /// encoded before. Entries for messages no longer present are dropped.
    pub fn build(&mut self, ids: &[u64], messages: &[Message]) -> Arc<[Wire]> {
        debug_assert_eq!(ids.len(), messages.len());
        let mut next = HashMap::with_capacity(ids.len());
        let mut out = Vec::with_capacity(ids.len());
        for (id, m) in ids.iter().zip(messages) {
            let w = self.map.remove(id).unwrap_or_else(|| encode(m));
            next.insert(*id, w.clone());
            out.push(w);
        }
        self.map = next;
        out.into()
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
    let one = body
        .get("messages")
        .and_then(|v| v.get(0))
        .cloned()
        .unwrap_or(Value::Null);
    serde_json::to_string(&one)
        .unwrap_or_else(|_| "null".into())
        .into()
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
        let bytes = splice(body, &wire).unwrap();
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
        // ID 2 replaced by 3 (an edit), ID 4 new: 1 is reused as it was.
        let b = cache.build(
            &[1, 3, 4],
            &[
                msg("user", "IGNORED"),
                msg("assistant", "c"),
                msg("user", "d"),
            ],
        );
        assert!(Arc::ptr_eq(&a[0], &b[0]), "reused, not encoded again");
        assert!(b[1].contains("\"c\"") && b[2].contains("\"d\""));
        assert_eq!(cache.cached(), 3);
    }
}
