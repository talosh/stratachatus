//! Per-chat identities and compression journal. Only plain messages go on the wire.
use crate::{api::types::Message, compact};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ops::{Deref, Range},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Identity {
    ids: Vec<u64>,
    next: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    messages: Vec<Message>,
    pub identity: Identity,
}

impl Deref for History {
    type Target = [Message];
    fn deref(&self) -> &[Message] {
        &self.messages
    }
}
#[cfg(test)]
impl std::ops::DerefMut for History {
    fn deref_mut(&mut self) -> &mut [Message] {
        &mut self.messages
    }
}
impl From<Vec<Message>> for History {
    fn from(messages: Vec<Message>) -> Self {
        let n = messages.len() as u64;
        Self {
            messages,
            identity: Identity {
                ids: (1..=n).collect(),
                next: n,
            },
        }
    }
}
impl Identity {
    /// The identity of a conversation read back from disk: its message IDs
    /// in order, and the last ID handed out.
    pub fn from_parts(ids: Vec<u64>, next: u64) -> Self {
        let next = next.max(ids.iter().copied().max().unwrap_or(0));
        Self { ids, next }
    }

    pub fn next(&self) -> u64 {
        self.next
    }
}

impl History {
    pub fn generation(&self) -> u64 {
        self.identity.next
    }
    pub fn ids(&self) -> &[u64] {
        &self.identity.ids
    }
    pub fn set_content(&mut self, i: usize, content: String) -> bool {
        if self[i].content.as_ref() == Some(&content) {
            return false;
        }
        let mut msg = self[i].clone();
        msg.content = Some(content);
        self.replace(i..i + 1, msg);
        true
    }
    /// Change message `i` (it gets a new ID, as with `set_content`).
    pub fn update(&mut self, i: usize, change: impl FnOnce(&mut Message)) -> bool {
        let mut msg = self[i].clone();
        change(&mut msg);
        if msg == self[i] {
            return false;
        }
        self.replace(i..i + 1, msg);
        true
    }
    pub fn push(&mut self, m: Message) {
        self.insert(self.len(), m);
    }
    pub fn insert(&mut self, i: usize, m: Message) {
        self.identity.next += 1;
        self.identity.ids.insert(i, self.identity.next);
        self.messages.insert(i, m);
    }
    pub fn remove(&mut self, i: usize) -> Message {
        self.identity.ids.remove(i);
        self.messages.remove(i)
    }
    pub fn pop(&mut self) -> Option<Message> {
        self.identity.ids.pop();
        self.messages.pop()
    }
    pub fn truncate(&mut self, n: usize) {
        self.identity.ids.truncate(n);
        self.messages.truncate(n);
    }
    #[cfg(test)]
    pub fn clear(&mut self) {
        self.truncate(0);
    }
    #[cfg(test)]
    pub fn extend(&mut self, messages: impl IntoIterator<Item = Message>) {
        for m in messages {
            self.push(m);
        }
    }
    fn replace(&mut self, range: Range<usize>, m: Message) -> u64 {
        self.identity.next += 1;
        self.identity
            .ids
            .splice(range.clone(), [self.identity.next]);
        self.messages.splice(range, [m]);
        self.identity.next
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum State {
    Pending,
    Compressing,
    Staged,
    Committed,
    Superseded,
}
use State::*;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub id: u64,
    /// Direct inputs, in prompt order. These IDs also key the archive.
    pub archive_refs: Vec<u64>,
    pub original_message_ids: Vec<u64>,
    pub source_hash: String,
    pub original_tokens: u64,
    pub compressed_tokens: u64,
    pub state: State,
    pub depth: u32,
    pub parents: Vec<u64>,
    pub output_id: Option<u64>,
    pub summary: Option<String>,
    attempt: u64,
    /// Summaries the model produced for this segment that failed validation.
    /// Idle work skips the segment after [`MAX_FAILURES`]; full compaction
    /// still covers it.
    #[serde(default)]
    failures: u32,
    /// Committed, and its sources and original IDs went to the transcript
    /// log (see [`Ledger::prune`]): the archive no longer holds them.
    #[serde(default)]
    pub pruned: bool,
}
const MAX_FAILURES: u32 = 2;
/// Smaller pending segments wait to be merged with a neighbour.
pub const MIN_SEGMENT_TOKENS: u64 = 1024;
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Ledger {
    pub records: BTreeMap<u64, Record>,
    pub archive: BTreeMap<u64, Message>,
    pub revision: u64,
    pub log: VecDeque<String>,
    /// Imported history without provenance stays verbatim during idle work.
    pub legacy_ids: BTreeSet<u64>,
    /// The last record ID handed out: pruning may remove the newest record,
    /// and IDs are never reused.
    #[serde(default)]
    pub last_id: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    pub id: u64,
    attempt: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Accounting {
    pub original: u64,
    pub active: u64,
    pub staged: u64,
    pub pending: u64,
    pub protected: u64,
    pub recovered: u64,
}

impl std::fmt::Display for Accounting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Ledger tokens (estimated) · original {} · active {} · staged {} · pending {} · protected {} · recovered {}",
            self.original, self.active, self.staged, self.pending, self.protected, self.recovered
        )
    }
}

fn hash<'a>(ids: &[u64], messages: impl Iterator<Item = &'a Message>) -> String {
    use ring::digest::{Context, SHA256};
    let mut ctx = Context::new(&SHA256);
    for (id, m) in ids.iter().zip(messages) {
        ctx.update(&id.to_le_bytes());
        let json = serde_json::to_vec(m).expect("serializable message");
        ctx.update(&(json.len() as u64).to_le_bytes());
        ctx.update(&json);
    }
    ctx.finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn source_hash(h: &History, r: Range<usize>) -> String {
    hash(&h.ids()[r.clone()], h[r].iter())
}

impl Ledger {
    /// Reject a damaged identity map or archive before opening the chat for
    /// writes. Legacy chats without metadata use a separate import path.
    pub fn validate_saved(&self, messages: &[Message], identity: &Identity) -> Result<(), String> {
        let ids: BTreeSet<_> = identity.ids.iter().copied().collect();
        if identity.ids.len() != messages.len()
            || ids.len() != messages.len()
            || ids.contains(&0)
            || ids.last().is_some_and(|id| *id > identity.next)
        {
            return Err("invalid active message IDs".into());
        }
        let mut claimed = BTreeSet::new();
        let mut outputs = BTreeSet::new();
        for (&key, s) in &self.records {
            if key != s.id
                || s.archive_refs.is_empty()
                // Parents may have been pruned (moved to the transcript log).
                || s.parents.iter().any(|id| *id >= key)
                || s.archive_refs
                    .iter()
                    .chain(&s.original_message_ids)
                    .any(|id| *id == 0 || *id > identity.next)
            {
                return Err(format!("invalid references in segment {key}"));
            }
            if s.pruned && s.state != Committed {
                return Err(format!("pruned segment {key} is not committed"));
            }
            // A pruned segment's sources are in the transcript log.
            if !s.pruned {
                if s.archive_refs
                    .iter()
                    .chain(&s.original_message_ids)
                    .any(|id| !self.archive.contains_key(id))
                {
                    return Err(format!("invalid references in segment {key}"));
                }
                if hash(
                    &s.archive_refs,
                    s.archive_refs.iter().map(|id| &self.archive[id]),
                ) != s.source_hash
                {
                    return Err(format!("invalid archive hash for segment {key}"));
                }
            }
            if matches!(s.state, Pending | Compressing | Staged)
                && s.archive_refs.iter().any(|&id| !claimed.insert(id))
            {
                return Err(format!("overlapping pending sources in segment {key}"));
            }
            if matches!(s.state, Committed | Staged)
                && s.summary.as_deref().is_none_or(|s| s.trim().is_empty())
            {
                return Err(format!("missing summary for segment {key}"));
            }
            if let Some(id) = s.output_id
                && (id > identity.next || !outputs.insert(id))
            {
                return Err(format!("invalid output identity in segment {key}"));
            }
            if s.state == Committed && s.output_id.is_none_or(|id| !ids.contains(&id)) {
                return Err(format!("missing active output of segment {key}"));
            }
        }
        if !claimed.is_disjoint(&outputs) {
            return Err("an incremental source is already compressed".into());
        }
        Ok(())
    }

    /// Let go of what only provenance needs, so the ledger stays the size
    /// of the live prompt in a chat that runs for months: superseded records
    /// go, a committed record drops its original IDs, and the archive keeps
    /// only the sources of records not yet committed. Returns what was let
    /// go, for the transcript log.
    pub fn prune(&mut self) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        self.last_id = self
            .last_id
            .max(self.records.last_key_value().map_or(0, |(id, _)| *id));
        let superseded: Vec<u64> = self
            .records
            .values()
            .filter(|s| s.state == Superseded)
            .map(|s| s.id)
            .collect();
        for id in superseded {
            if let Some(r) = self.records.remove(&id) {
                out.push(serde_json::json!({ "record": r }));
            }
        }
        for s in self.records.values_mut() {
            if s.state == Committed && !s.pruned {
                out.push(serde_json::json!({ "record": &*s }));
                s.pruned = true;
                s.original_message_ids = Vec::new();
            }
        }
        let needed: BTreeSet<u64> = self
            .records
            .values()
            .filter(|s| !s.pruned)
            .flat_map(|s| s.archive_refs.iter().chain(&s.original_message_ids))
            .copied()
            .collect();
        let gone: Vec<u64> = self
            .archive
            .keys()
            .filter(|id| !needed.contains(id))
            .copied()
            .collect();
        for id in gone {
            if let Some(m) = self.archive.remove(&id) {
                out.push(serde_json::json!({ "message_id": id, "message": m }));
            }
        }
        if !out.is_empty() {
            self.revision += 1;
        }
        out
    }

    pub fn is_output(&self, id: u64) -> bool {
        self.records
            .values()
            .any(|s| s.output_id == Some(id) && s.state == Committed)
    }
    fn note(&mut self, id: u64, action: &str) {
        self.revision += 1;
        if self.log.len() >= 128 {
            self.log.pop_front();
        }
        let r = &self.records[&id];
        self.log.push_back(format!(
            "{} segment {id} {action} · {} original / {} summary tokens · depth {}",
            self.revision, r.original_tokens, r.compressed_tokens, r.depth
        ));
    }
    pub fn staged(&self) -> usize {
        self.records.values().filter(|s| s.state == Staged).count()
    }
    /// Estimated tokens activating every staged summary would free.
    pub fn staged_savings(&self) -> u64 {
        self.records
            .values()
            .filter(|s| s.state == Staged)
            .map(|s| s.original_tokens.saturating_sub(s.compressed_tokens))
            .sum()
    }
    /// Estimated tokens the committed summaries replaced, net of their size.
    pub fn recovered(&self) -> u64 {
        self.records
            .values()
            .filter(|s| s.state == Committed)
            .map(|s| s.original_tokens.saturating_sub(s.compressed_tokens))
            .sum()
    }
    fn outputs(&self) -> BTreeMap<u64, &Record> {
        self.records
            .values()
            .filter(|s| s.state == Committed)
            .filter_map(|s| Some((s.output_id?, s)))
            .collect()
    }
    /// Eligibility is a property of the current prompt. Compression identity
    /// comes exclusively from records and message IDs.
    pub fn eligible(&self, h: &History, keep: u64) -> Vec<bool> {
        let summaries = self.outputs();
        let mut active = h.len();
        let mut answered = true;
        for (i, m) in h.iter().enumerate() {
            if m.role == "user" && answered && !summaries.contains_key(&h.ids()[i]) {
                active = i;
                answered = false;
            } else if m.role == "assistant" && m.tool_calls.is_none() {
                answered = true;
            }
        }
        let end = compact::complete_prefix(h).len();
        let mut cut = 0;
        let mut tail = 0;
        for i in (0..end).rev() {
            tail += compact::est_tokens(&h[i]);
            if tail >= keep && matches!(h[i].role.as_str(), "assistant" | "user") {
                cut = i;
                break;
            }
        }
        h.iter()
            .enumerate()
            .map(|(i, m)| {
                i < cut
                    && m.role != "system"
                    && (m.role != "user" || i < active || summaries.contains_key(&h.ids()[i]))
            })
            .collect()
    }
    fn new_record(&mut self, h: &History, positions: &[usize], parents: Vec<u64>) -> u64 {
        let ids: Vec<_> = positions.iter().map(|&i| h.ids()[i]).collect();
        let outputs = self.outputs();
        let mut originals = Vec::new();
        let mut original_tokens = 0;
        let mut depth = 0;
        for &i in positions {
            if let Some(p) = outputs.get(&h.ids()[i]) {
                originals.extend_from_slice(&p.original_message_ids);
                original_tokens += p.original_tokens;
                depth = depth.max(p.depth + 1);
            } else {
                originals.push(h.ids()[i]);
                original_tokens += compact::est_tokens(&h[i]);
            }
        }
        for &i in positions {
            self.archive
                .entry(h.ids()[i])
                .or_insert_with(|| h[i].clone());
        }
        let source_hash = hash(&ids, positions.iter().map(|&i| &h[i]));
        let id = self
            .last_id
            .max(self.records.last_key_value().map_or(0, |(id, _)| *id))
            + 1;
        self.last_id = id;
        self.records.insert(
            id,
            Record {
                id,
                archive_refs: ids,
                original_message_ids: originals,
                source_hash,
                original_tokens,
                compressed_tokens: 0,
                state: Pending,
                depth,
                parents,
                output_id: None,
                summary: None,
                attempt: 0,
                failures: 0,
                pruned: false,
            },
        );
        self.note(id, "pending");
        id
    }
    /// Partition unclaimed history once. Tool calls and their results form
    /// indivisible units, even when one unit exceeds the idle budget.
    pub fn plan(&mut self, h: &History, eligible: &[bool]) {
        let by_id: BTreeMap<_, _> = h.ids().iter().enumerate().map(|(i, &id)| (id, i)).collect();
        // IDs are immutable. An inserted message can split an outstanding
        // range. Keep its record and archive, release its surviving inputs.
        let invalid: Vec<_> = self
            .records
            .values()
            .filter(|s| {
                matches!(s.state, Pending | Staged)
                    && !s
                        .archive_refs
                        .first()
                        .and_then(|id| by_id.get(id))
                        .is_some_and(|&i| {
                            h.ids().get(i..i + s.archive_refs.len()) == Some(&s.archive_refs)
                        })
            })
            .map(|s| s.id)
            .collect();
        for id in invalid {
            self.records.get_mut(&id).unwrap().state = Superseded;
            self.note(id, "superseded after source edit");
        }
        let mut claimed = self.legacy_ids.clone();
        for s in self.records.values() {
            match s.state {
                Pending | Compressing | Staged => claimed.extend(&s.archive_refs),
                Committed => claimed.extend(s.output_id),
                Superseded => {}
            }
        }
        let mut batch = Vec::new();
        let mut tokens = 0;
        let mut i = 0;
        while i < h.len() {
            let mut end = i + 1;
            if h[i].tool_calls.is_some() {
                while end < h.len() && h[end].role == "tool" {
                    end += 1;
                }
            }
            let available = (i..end).all(|j| eligible[j] && !claimed.contains(&h.ids()[j]));
            let size = if available {
                compact::est_tokens_all(&h[i..end])
            } else {
                0
            };
            if !batch.is_empty() && (!available || tokens + size > 4096) {
                self.new_record(h, &batch, vec![]);
                batch.clear();
                tokens = 0;
            }
            if available {
                batch.extend(i..end);
                tokens += size;
                if tokens >= 2048 {
                    self.new_record(h, &batch, vec![]);
                    batch.clear();
                    tokens = 0;
                }
            }
            i = end;
        }
        if !batch.is_empty() {
            self.new_record(h, &batch, vec![]);
        }
        let starts: BTreeMap<_, _> = self
            .records
            .values()
            .filter(|s| s.state == Pending && s.attempt == 0)
            .map(|s| (s.archive_refs[0], s.id))
            .collect();
        let mut group = Vec::new();
        let mut total = 0;
        let mut i = 0;
        while i < h.len() {
            let Some(&id) = starts.get(&h.ids()[i]) else {
                group.clear();
                total = 0;
                i += 1;
                continue;
            };
            let s = &self.records[&id];
            let end = i + s.archive_refs.len();
            if total + s.original_tokens > 4096 || !eligible[i..end].iter().all(|v| *v) {
                group.clear();
                total = 0;
            }
            if eligible[i..end].iter().all(|v| *v) {
                group.push(id);
                total += s.original_tokens;
                if total >= 2048 {
                    if group.len() > 1 {
                        let start = by_id[&self.records[&group[0]].archive_refs[0]];
                        self.new_record(h, &(start..end).collect::<Vec<_>>(), group.clone());
                        for parent in group.drain(..) {
                            self.records.get_mut(&parent).unwrap().state = Superseded;
                            self.note(parent, "merged pending");
                        }
                    }
                    group.clear();
                    total = 0;
                }
            }
            i = end;
        }
    }
    fn locate(h: &History, s: &Record) -> Option<Range<usize>> {
        let i = h
            .ids()
            .iter()
            .position(|id| Some(id) == s.archive_refs.first())?;
        let r = i..i + s.archive_refs.len();
        (h.ids().get(r.clone()) == Some(s.archive_refs.as_slice())
            && hash(&s.archive_refs, h[r.clone()].iter()) == s.source_hash)
            .then_some(r)
    }
    /// Start the oldest pending segment of `MIN_SEGMENT_TOKENS..=max` tokens.
    /// A tool call with its results is one segment however large: `max` is
    /// what its request can still fit.
    pub fn begin(
        &mut self,
        h: &History,
        eligible: &[bool],
        max: u64,
    ) -> Option<(Ticket, Range<usize>)> {
        if self.records.values().any(|s| s.state == Compressing) {
            return None;
        }
        let candidates: BTreeMap<_, _> = self
            .records
            .values()
            .filter(|s| {
                s.state == Pending
                    && s.failures < MAX_FAILURES
                    && (MIN_SEGMENT_TOKENS..=max).contains(&s.original_tokens)
            })
            .map(|s| (s.archive_refs[0], s.id))
            .collect();
        for first in h.ids() {
            let Some(&id) = candidates.get(first) else {
                continue;
            };
            let Some(r) = Self::locate(h, &self.records[&id]) else {
                continue;
            };
            if !eligible[r.clone()].iter().all(|v| *v) {
                continue;
            }
            let s = self.records.get_mut(&id).unwrap();
            s.attempt += 1;
            s.state = Compressing;
            let ticket = Ticket {
                id,
                attempt: s.attempt,
            };
            self.note(id, "compressing");
            return Some((ticket, r));
        }
        None
    }
    fn owns(&self, t: Ticket) -> bool {
        self.records
            .get(&t.id)
            .is_some_and(|s| s.attempt == t.attempt && s.state == Compressing)
    }
    pub fn cancel(&mut self, t: Ticket) {
        if self.owns(t) {
            self.records.get_mut(&t.id).unwrap().state = Pending;
            self.note(t.id, "returned to pending");
        }
    }
    /// The model's summary was unusable. The segment returns to pending and
    /// counts a failure, unlike [`Ledger::cancel`] (preemption, link errors).
    pub fn reject(&mut self, t: Ticket, why: &str) {
        if self.owns(t) {
            let s = self.records.get_mut(&t.id).unwrap();
            s.state = Pending;
            s.failures += 1;
            let skip = if s.failures >= MAX_FAILURES {
                ", skipped by idle work"
            } else {
                ""
            };
            self.note(t.id, &format!("rejected: {why}{skip}"));
        }
    }
    pub fn recover(&mut self) {
        let tickets: Vec<_> = self
            .records
            .values()
            .filter(|s| s.state == Compressing)
            .map(|s| Ticket {
                id: s.id,
                attempt: s.attempt,
            })
            .collect();
        for t in tickets {
            self.cancel(t);
        }
    }
    fn rendered(text: &str) -> Message {
        compact::user(format!(
            "{}\n{text}\n{}",
            compact::SUMMARY_OPEN,
            compact::SUMMARY_CLOSE
        ))
    }
    pub fn stage(&mut self, h: &History, t: Ticket, summary: String) -> bool {
        if !self.owns(t) {
            return false;
        }
        let s = &self.records[&t.id];
        if Self::locate(h, s).is_none() {
            self.cancel(t);
            return false;
        }
        let tokens = compact::est_tokens(&Self::rendered(&summary));
        let why = if summary.trim().is_empty() {
            Some("empty")
        } else if compact::est_text_tokens(&summary) > 640 {
            Some("too long")
        } else if tokens >= s.original_tokens * 3 / 4 {
            Some("insufficient savings")
        } else {
            None
        };
        if let Some(why) = why {
            self.reject(t, why);
            return false;
        }
        let s = self.records.get_mut(&t.id).unwrap();
        s.depth = 1;
        s.state = Staged;
        s.compressed_tokens = tokens;
        s.summary = Some(summary);
        self.note(t.id, "staged");
        true
    }
    /// Resolve every range and hash before the first mutation. Offsets live
    /// only for the duration of this synchronous commit.
    pub fn activate(&mut self, h: &mut History, eligible: &[bool]) -> Option<String> {
        let mut batch = Vec::new();
        for s in self.records.values().filter(|s| s.state == Staged) {
            let r = Self::locate(h, s)?;
            if !eligible.get(r.clone())?.iter().all(|v| *v) {
                return None;
            }
            let text = s.summary.as_ref()?;
            if text.trim().is_empty()
                || compact::est_tokens(&Self::rendered(text)) != s.compressed_tokens
                || s.compressed_tokens >= s.original_tokens * 3 / 4
            {
                return None;
            }
            batch.push((r, s.id, text.clone()));
        }
        batch.sort_by_key(|(r, _, _)| r.start);
        if batch.windows(2).any(|w| w[0].0.end > w[1].0.start) {
            return None;
        }
        let last = batch.last()?.2.clone();
        for (r, id, text) in batch.into_iter().rev() {
            let output = h.replace(r, Self::rendered(&text));
            let s = self.records.get_mut(&id).unwrap();
            s.output_id = Some(output);
            s.state = Committed;
            self.note(id, "committed");
        }
        Some(last)
    }
    /// Staged summaries whose sources all lie in `positions`, oldest first.
    /// Full compaction supersedes them; it carries their text instead of
    /// discarding validated detail.
    pub fn staged_within(&self, h: &History, positions: &[usize]) -> Vec<String> {
        let inside: BTreeSet<_> = positions.iter().map(|&i| h.ids()[i]).collect();
        let mut found: Vec<_> = self
            .records
            .values()
            .filter(|s| s.state == Staged)
            .filter(|s| s.archive_refs.iter().all(|id| inside.contains(id)))
            .filter_map(|s| Some((Self::locate(h, s)?.start, s.summary.clone()?)))
            .collect();
        found.sort_by_key(|(start, _)| *start);
        found.into_iter().map(|(_, text)| text).collect()
    }
    /// The full job validates its captured (ID, message) prefix before calling
    /// this. Consolidate only displaced IDs. Protected messages retain identity.
    pub fn consolidate(
        &mut self,
        h: &mut History,
        positions: &[usize],
        message: Message,
        text: String,
    ) -> u64 {
        let inputs: BTreeSet<_> = positions.iter().map(|&i| h.ids()[i]).collect();
        let parents: Vec<_> = self
            .records
            .values()
            .filter(|s| match s.state {
                Committed => s.output_id.is_some_and(|id| inputs.contains(&id)),
                Pending | Staged | Compressing => {
                    s.archive_refs.iter().any(|id| inputs.contains(id))
                }
                Superseded => false,
            })
            .map(|s| s.id)
            .collect();
        let id = self.new_record(h, positions, parents.clone());
        for parent in parents {
            self.records.get_mut(&parent).unwrap().state = Superseded;
            self.note(parent, "superseded");
        }
        let mut index = 0;
        h.messages.retain(|_| {
            let keep = !inputs.contains(&h.identity.ids[index]);
            index += 1;
            keep
        });
        h.identity.ids.retain(|mid| !inputs.contains(mid));
        let compressed_tokens = compact::est_tokens(&message);
        h.insert(positions[0], message);
        let s = self.records.get_mut(&id).unwrap();
        s.output_id = Some(h.ids()[positions[0]]);
        s.state = Committed;
        s.summary = Some(text);
        s.depth = s.depth.max(1);
        s.compressed_tokens = compressed_tokens;
        self.note(id, "committed full summary");
        id
    }
    pub fn statistics(&self, h: &History, eligible: &[bool]) -> Accounting {
        let outputs = self.outputs();
        let (mut original, mut active, mut staged, mut pending, mut protected) = (0, 0, 0, 0, 0);
        for (i, m) in h.iter().enumerate() {
            let n = compact::est_tokens(m);
            active += n;
            let record = outputs.get(&h.ids()[i]);
            original += record.map_or(n, |s| s.original_tokens);
            if !eligible[i] || self.legacy_ids.contains(&h.ids()[i]) {
                protected += n;
            } else if record.is_none() {
                pending += n;
            }
        }
        for s in self.records.values().filter(|s| s.state == Staged) {
            staged += s.compressed_tokens;
            if let Some(r) = Self::locate(h, s) {
                pending -= r
                    .filter(|&i| eligible[i])
                    .map(|i| compact::est_tokens(&h[i]))
                    .sum::<u64>();
            }
        }
        Accounting {
            original,
            active,
            staged,
            pending,
            protected,
            recovered: original.saturating_sub(active),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_summaries_are_retried_once_then_skipped() {
        let (h, mut l, e) = fixture();
        let (t, _) = l.begin(&h, &e, u64::MAX).unwrap();
        l.cancel(t); // preemption is not the model's fault
        let (t, _) = l.begin(&h, &e, u64::MAX).unwrap();
        assert!(!l.stage(&h, t, "x".repeat(3000)));
        assert_eq!(l.records[&t.id].state, Pending);
        let (retry, _) = l.begin(&h, &e, u64::MAX).unwrap();
        assert_eq!(retry.id, t.id, "one retry");
        l.reject(retry, "summary ended without a normal stop");
        let (next, _) = l.begin(&h, &e, u64::MAX).unwrap();
        assert_ne!(next.id, t.id, "skipped after two failures");
        l.cancel(next);
        assert!(l.log.back().is_some());
        assert!(l.log.iter().any(|e| e.contains("skipped by idle work")));
        // Saves from before the counter existed load with no failures.
        let mut json = serde_json::to_value(&l).unwrap();
        for r in json["records"].as_object_mut().unwrap().values_mut() {
            r.as_object_mut().unwrap().remove("failures");
        }
        let old: Ledger = serde_json::from_value(json).unwrap();
        assert_eq!(old.begin_preview(&h, &e), Some(t.id));
    }
    impl Ledger {
        fn begin_preview(mut self, h: &History, e: &[bool]) -> Option<u64> {
            self.begin(h, e, u64::MAX).map(|(t, _)| t.id)
        }
    }

    #[test]
    fn staged_savings_count_only_staged_records() {
        let (h, mut l, e) = fixture();
        assert_eq!(l.staged_savings(), 0);
        let (t, _) = l.begin(&h, &e, u64::MAX).unwrap();
        assert_eq!(l.staged_savings(), 0);
        assert!(l.stage(&h, t, "Short result.".into()));
        let s = &l.records[&t.id];
        assert_eq!(l.staged_savings(), s.original_tokens - s.compressed_tokens);
        assert_eq!(l.recovered(), 0, "staged is not recovered yet");
    }

    fn fixture() -> (History, Ledger, Vec<bool>) {
        // Two pairs with byte-identical payloads have distinct provenance.
        let h = History::from(vec![compact::user("a".repeat(4000)); 4]);
        let eligible = vec![true; 4];
        let mut l = Ledger::default();
        l.plan(&h, &eligible);
        assert_eq!(l.records.len(), 2);
        (h, l, eligible)
    }

    #[test]
    fn pruning_keeps_the_ledger_to_the_live_prompt() {
        let (mut h, mut l, e) = fixture();
        for _ in 0..2 {
            let (t, _) = l.begin(&h, &e, u64::MAX).unwrap();
            assert!(l.stage(&h, t, "Short result.".into()));
        }
        l.activate(&mut h, &e).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!(l.archive.len(), 4, "the four originals");
        // Full compaction folds both summaries into one.
        let full = l.consolidate(&mut h, &[0, 1], compact::user("all".into()), "all".into());
        assert_eq!(l.records.len(), 3);
        let before = l.revision;
        let gone = l.prune();
        assert!(l.revision > before);
        assert_eq!(l.records.len(), 1, "the superseded two are gone");
        assert!(l.records[&full].pruned);
        assert!(l.records[&full].original_message_ids.is_empty());
        assert!(l.archive.is_empty(), "nothing live needs a source");
        // 2 removed + 1 committed record, 6 archived messages (4 + 2 outputs).
        let records = gone.iter().filter(|v| v.get("record").is_some()).count();
        let messages = gone.iter().filter(|v| v.get("message").is_some()).count();
        assert_eq!((records, messages), (3, 6), "{gone:?}");
        assert!(l.prune().is_empty(), "nothing more to let go");
        // The saved form still validates, and opens.
        let saved: Ledger = serde_json::from_slice(&serde_json::to_vec(&l).unwrap()).unwrap();
        saved.validate_saved(&h, &h.identity).unwrap();
        assert!(l.is_output(h.ids()[0]));
        // New records never reuse an ID, also when the newest was pruned.
        l.records.get_mut(&full).unwrap().state = Superseded;
        l.prune();
        assert!(l.records.is_empty());
        h.push(compact::user("b".repeat(9000)));
        l.plan(&h, &[false, true]);
        assert!(
            l.records.keys().all(|id| *id > full),
            "{:?}",
            l.records.keys()
        );
    }

    #[test]
    fn restart_requeues_only_the_unfinished_attempt() {
        let (h, mut l, e) = fixture();
        let (one, _) = l.begin(&h, &e, u64::MAX).unwrap();
        assert!(l.stage(&h, one, "First result".into()));
        let (two, _) = l.begin(&h, &e, u64::MAX).unwrap();
        let mut restored: Ledger =
            serde_json::from_slice(&serde_json::to_vec(&l).unwrap()).unwrap();
        restored.validate_saved(&h, &h.identity).unwrap();
        restored.recover();
        assert_eq!(restored.records[&one.id].state, Staged);
        assert_eq!(restored.records[&two.id].state, Pending);
        let (retry, _) = restored.begin(&h, &e, u64::MAX).unwrap();
        assert_eq!(retry.id, two.id);
        assert_ne!(retry, two);
        restored.cancel(two);
        assert!(!restored.stage(&h, two, "stale".into()));
        assert_eq!(restored.records[&two.id].state, Compressing);
        restored.cancel(retry);
        assert_eq!(
            restored.records[&one.id].summary.as_deref(),
            Some("First result")
        );
    }

    #[test]
    fn duplicate_plans_never_recompress_committed_ids() {
        let (mut h, mut l, e) = fixture();
        l.plan(&h, &e);
        assert_eq!(l.records.len(), 2);
        let (first, _) = l.begin(&h, &e, u64::MAX).unwrap();
        assert!(l.begin(&h, &e, u64::MAX).is_none());
        l.stage(&h, first, "Prepared".into());
        assert!(!l.stage(&h, first, "Duplicate".into()));
        let original_ids = h.ids().to_vec();
        // Inserting before the source must not redirect its activation.
        h.insert(0, compact::user("prefix".into()));
        let e = vec![false, true, true, true, true];
        l.activate(&mut h, &e).unwrap();
        assert_eq!(&h.ids()[2..], &original_ids[2..]);
        l.plan(&h, &[false, true, true, true]);
        assert_eq!(l.records.len(), 2);
        assert_eq!(l.records[&first.id].original_message_ids, original_ids[..2]);
    }

    #[test]
    fn overlapping_or_stale_batch_never_partially_commits() {
        let (mut h, mut l, e) = fixture();
        for _ in 0..2 {
            let (t, _) = l.begin(&h, &e, u64::MAX).unwrap();
            l.stage(&h, t, "Prepared".into());
        }
        let mut overlapping = l.records[&1].clone();
        overlapping.id = 3;
        l.records.insert(3, overlapping);
        let original = h.clone();
        assert!(l.activate(&mut h, &e).is_none());
        assert!(l.validate_saved(&h, &h.identity).is_err());
        assert_eq!(h, original);
        l.records.remove(&3);
        // Simulate a corrupt payload beneath otherwise correct IDs.
        h[3].content = Some("changed".into());
        assert!(l.activate(&mut h, &e).is_none());
        assert_eq!(h.ids(), original.ids());
        assert_eq!(l.staged(), 2);
    }

    #[test]
    fn full_compaction_preserves_ancestry_originals_and_protected_ids() {
        let (mut h, mut l, e) = fixture();
        let originals = h.clone();
        let (first, _) = l.begin(&h, &e, u64::MAX).unwrap();
        l.stage(&h, first, "segment".into());
        l.activate(&mut h, &e).unwrap();
        h.insert(1, compact::user("protected instruction".into()));
        let protected = h.ids()[1];
        let next = l.consolidate(
            &mut h,
            &[0, 2, 3],
            compact::user("full".into()),
            "full".into(),
        );
        assert_eq!(l.records[&next].parents, vec![1, 2]);
        assert_eq!(l.records[&next].depth, 2);
        assert_eq!(l.records[&next].original_message_ids, originals.ids());
        assert_eq!(
            l.records[&next].original_tokens,
            compact::est_tokens_all(&originals)
        );
        assert_eq!(l.records[&first.id].state, Superseded);
        assert_eq!(h.ids()[1], protected);
        for (&id, m) in originals.ids().iter().zip(originals.iter()) {
            assert_eq!(l.archive[&id], *m);
        }
        l.validate_saved(&h, &h.identity).unwrap();
    }

    #[test]
    fn preparing_a_summary_changes_only_staged_and_pending_counts() {
        let (mut h, mut l, e) = fixture();
        let original = compact::est_tokens_all(&h);
        let (t, _) = l.begin(&h, &e, u64::MAX).unwrap();
        l.stage(&h, t, "Ready".into());
        let queued = l.statistics(&h, &e);
        let summary = l.records[&t.id].compressed_tokens;
        assert_eq!(
            queued,
            Accounting {
                original,
                active: original,
                staged: summary,
                pending: original / 2,
                protected: 0,
                recovered: 0
            }
        );
        l.activate(&mut h, &e).unwrap();
        let activated = l.statistics(&h, &[false, true, true]);
        assert_eq!(activated.original, original);
        assert_eq!(activated.active, original / 2 + summary);
        assert_eq!(activated.staged, 0);
        assert_eq!(activated.protected, summary);
        assert_eq!(activated.recovered, original - activated.active);
    }

    #[test]
    fn large_tool_rounds_and_small_leftovers_are_compressed_when_they_fit() {
        let call = |id: &str| Message {
            role: "assistant".into(),
            tool_calls: Some(vec![crate::api::types::ToolCall {
                id: id.into(),
                call_type: "function".into(),
                function: crate::api::types::FunctionCall {
                    name: "shell".into(),
                    arguments: "{}".into(),
                },
            }]),
            ..compact::user(String::new())
        };
        let result = |id: &str, chars: usize| Message {
            role: "tool".into(),
            tool_call_id: Some(id.into()),
            ..compact::user("r".repeat(chars))
        };
        // A 6K-token tool round (one unit), then a 1.5K leftover.
        let h = History::from(vec![
            call("a"),
            result("a", 24_000),
            compact::user("u".repeat(6_000)),
        ]);
        let e = vec![true; 3];
        let mut l = Ledger::default();
        l.plan(&h, &e);
        let sizes: Vec<_> = l.records.values().map(|s| s.original_tokens).collect();
        assert!(
            sizes[0] > 4096 && (MIN_SEGMENT_TOKENS..2048).contains(&sizes[1]),
            "{sizes:?}"
        );
        // Too large for the room left in the window: the leftover goes first.
        let (t, r) = l.begin(&h, &e, 4096).unwrap();
        assert_eq!(r, 2..3);
        l.cancel(t);
        let (_, r) = l.begin(&h, &e, u64::MAX).unwrap();
        assert_eq!(r, 0..2, "the whole tool round");
    }

    #[test]
    fn user_authored_summary_marker_is_ordinary_history() {
        let mut h = History::default();
        h.push(compact::user(format!(
            "{}{}",
            compact::SUMMARY_OPEN,
            "x".repeat(8000)
        )));
        h.push(Message {
            role: "assistant".into(),
            ..compact::user("answer".into())
        });
        h.push(compact::user("current request".into()));
        let mut l = Ledger::default();
        let eligible = l.eligible(&h, 1);
        assert_eq!(eligible, [true, true, false]);
        l.plan(&h, &eligible);
        assert_eq!(l.begin(&h, &eligible, u64::MAX).unwrap().1, 0..1);
    }
}
