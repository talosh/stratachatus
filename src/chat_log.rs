//! A chat's conversation on disk as a segmented, append-only log.
//!
//! A chat that runs for weeks holds tens of thousands of messages (on a
//! seamless server nothing leaves the conversation: the server compacts its
//! own copy and needs the originals to recognise it). Writing the whole chat
//! as one JSON file on every change meant 90 MB every 10-30 seconds. Here:
//!
//! - **Segments.** `conv/<first>-<gen>.jsonl`: one message per line,
//!   `{"id": <message ID>, "m": <message>}`, `first` the index of its first
//!   message. A segment rolls past [`SEGMENT_BYTES`] (a soft limit: the line
//!   that crosses it is kept whole).
//! - **Cold segments compressed.** All but the two newest are zstd level 19
//!   (`.jsonl.zst`, ~5.7x on chat JSON, ~3 s per segment on a writer thread,
//!   once). The two newest stay plain, so the edits a chat makes to recent
//!   messages (thinking left out when a turn ends) rewrite a few MB at most.
//! - **Writes are diffs.** Messages never change in place: an edit gives a
//!   message a new ID (`compression_ledger::History`). Comparing the ID list
//!   with the one on disk tells what to do: append the new tail (the usual
//!   case), patch a few edited messages in their segments, or cut the log
//!   where the history was restructured and write from there.
//! - **Crash safety.** A file that replaces another gets a new generation in
//!   its name and is synced before the chat's `state.json` names it;
//!   `state.json` is replaced atomically (temp file, fsync, rename, fsync of
//!   the folder) and is the commit point; files it no longer names are
//!   deleted after. Appends to the newest segment are synced before the
//!   state that counts them, and a reader takes only the counted lines, so a
//!   torn last line (a crash mid-append) is never read; that segment is
//!   rewritten clean before the next append.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::api::types::Message;

/// A segment rolls once it is this large (plain bytes).
pub const SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
/// Segments kept uncompressed at the end of the log.
pub const PLAIN_TAIL: usize = 2;
/// zstd level for cold segments.
pub const ZSTD_LEVEL: i32 = 19;
/// More edited messages than this, and the log is cut and written again
/// from the first of them instead.
const MAX_PATCHES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub first: usize,
    pub count: usize,
    pub file: String,
    pub zst: bool,
    /// Plain bytes of the counted lines.
    pub bytes: u64,
}

/// What a save has to do, found from the message IDs alone.
#[derive(Debug, PartialEq, Eq)]
pub enum Plan {
    /// Nothing changed below `from`; messages `from..` are new.
    Append { from: usize },
    /// Messages at these indices were edited in place, and `from..` are new.
    Patch { at: Vec<usize>, from: usize },
    /// The history changed in its structure at `from`: write from there.
    Rewrite { from: usize },
}

/// Compare the IDs on disk with the conversation's.
pub fn plan(old: &[u64], new: &[u64]) -> Plan {
    let d = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    if d == old.len() {
        return Plan::Append { from: d };
    }
    if new.len() >= old.len() {
        let at: Vec<usize> = (d..old.len()).filter(|&i| old[i] != new[i]).collect();
        if at.len() <= MAX_PATCHES {
            // A replacement has a fresh ID; an ID seen before at another
            // place means messages moved (an insert or a removal).
            let known: HashSet<u64> = old.iter().copied().collect();
            if at.iter().all(|&i| !known.contains(&new[i])) {
                return Plan::Patch {
                    at,
                    from: old.len(),
                };
            }
        }
    }
    Plan::Rewrite { from: d }
}

/// A plan with the messages it needs: what the writer thread gets.
#[derive(Debug)]
pub enum Change {
    Append(Vec<(u64, Message)>),
    Patch {
        at: Vec<(usize, u64, Message)>,
        append: Vec<(u64, Message)>,
    },
    Rewrite {
        from: usize,
        lines: Vec<(u64, Message)>,
    },
}

impl Change {
    /// Cut out of the conversation what `plan` needs (clones of only those).
    pub fn of(plan: &Plan, ids: &[u64], messages: &[Message]) -> Self {
        let tail = |from: usize| -> Vec<(u64, Message)> {
            ids[from..]
                .iter()
                .copied()
                .zip(messages[from..].iter().cloned())
                .collect()
        };
        match plan {
            Plan::Append { from } => Change::Append(tail(*from)),
            Plan::Patch { at, from } => Change::Patch {
                at: at
                    .iter()
                    .map(|&i| (i, ids[i], messages[i].clone()))
                    .collect(),
                append: tail(*from),
            },
            Plan::Rewrite { from } => Change::Rewrite {
                from: *from,
                lines: tail(*from),
            },
        }
    }
}

#[derive(Serialize)]
struct LineOut<'a> {
    id: u64,
    m: &'a Message,
}

#[derive(Deserialize)]
struct LineIn {
    id: u64,
    m: Message,
}

fn encode(id: u64, m: &Message) -> std::io::Result<Vec<u8>> {
    let mut v = serde_json::to_vec(&LineOut { id, m })?;
    v.push(b'\n');
    Ok(v)
}

/// The log as the writer knows it.
#[derive(Debug, Default)]
pub struct ConvLog {
    dir: PathBuf,
    pub segments: Vec<Segment>,
    /// IDs of every message on disk, in order.
    pub ids: Vec<u64>,
    /// File-name generation, so a replaced file never overwrites one that
    /// the committed state names.
    pub generation: u64,
    /// The newest segment's file may hold lines past its count (an append
    /// whose state was never committed, or a torn line): rewrite it before
    /// appending to it.
    dirty_tail: bool,
    /// Files to delete once the state that no longer names them is in.
    obsolete: Vec<PathBuf>,
}

impl ConvLog {
    /// An empty log in `dir` (`<chat>/conv`).
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            ..Default::default()
        }
    }

    /// Open the log a committed state describes; returns it with the
    /// messages and their IDs.
    pub fn open(
        dir: PathBuf,
        segments: Vec<Segment>,
        generation: u64,
    ) -> std::io::Result<(Self, Vec<(u64, Message)>)> {
        let mut all = Vec::new();
        let mut dirty_tail = false;
        for (i, s) in segments.iter().enumerate() {
            if s.first != all.len() {
                return Err(std::io::Error::other(format!(
                    "segment {} starts at {}, expected {}",
                    s.file,
                    s.first,
                    all.len()
                )));
            }
            let (lines, extra) = read_segment(&dir, s)?;
            if lines.len() < s.count {
                return Err(std::io::Error::other(format!(
                    "segment {} holds {} of its {} messages",
                    s.file,
                    lines.len(),
                    s.count
                )));
            }
            if extra && i + 1 == segments.len() {
                dirty_tail = true;
            }
            all.extend(lines.into_iter().take(s.count));
        }
        let ids = all.iter().map(|(id, _)| *id).collect();
        let log = Self {
            dir,
            segments,
            ids,
            generation,
            dirty_tail,
            obsolete: Vec::new(),
        };
        Ok((log, all))
    }

    fn total(&self) -> usize {
        self.segments.last().map_or(0, |s| s.first + s.count)
    }

    fn path(&self, file: &str) -> PathBuf {
        self.dir.join(file)
    }

    fn new_name(&mut self, first: usize, zst: bool) -> String {
        self.generation += 1;
        format!(
            "{first:012}-{:06}.jsonl{}",
            self.generation,
            if zst { ".zst" } else { "" }
        )
    }

    /// Apply a change. The files are written and synced; the caller then
    /// commits the state (with [`ConvLog::segments`]) and calls
    /// [`ConvLog::committed`].
    pub fn apply(&mut self, change: Change) -> std::io::Result<()> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)?;
        if self.ids.len() != self.total() {
            // An earlier write failed half-way: start over.
            self.truncate(0)?;
        }
        match change {
            Change::Append(lines) => self.append(&lines)?,
            Change::Patch { at, append } => {
                self.patch(&at)?;
                self.append(&append)?;
            }
            Change::Rewrite { from, lines } => {
                self.truncate(from)?;
                self.append(&lines)?;
            }
        }
        self.seal_cold()
    }

    /// The state naming the current files is on disk: delete the old ones.
    pub fn committed(&mut self) {
        for p in self.obsolete.drain(..) {
            let _ = fs::remove_file(p);
        }
    }

    /// Write `lines` (encoded) as a new file for segment `first`.
    fn write_segment(
        &mut self,
        first: usize,
        lines: &[Vec<u8>],
        zst: bool,
    ) -> std::io::Result<Segment> {
        let file = self.new_name(first, zst);
        let path = self.path(&file);
        let bytes: u64 = lines.iter().map(|l| l.len() as u64).sum();
        let mut plain = Vec::with_capacity(bytes as usize);
        for l in lines {
            plain.extend_from_slice(l);
        }
        let data = if zst {
            zstd::bulk::compress(&plain, ZSTD_LEVEL)?
        } else {
            plain
        };
        let mut f = private_new(&path)?;
        f.write_all(&data)?;
        f.sync_data()?;
        Ok(Segment {
            first,
            count: lines.len(),
            file,
            zst,
            bytes,
        })
    }

    /// The counted lines of segment `i`, encoded.
    fn lines_of(&self, i: usize) -> std::io::Result<Vec<Vec<u8>>> {
        let s = &self.segments[i];
        let raw = read_raw(&self.path(&s.file), s.zst)?;
        Ok(raw
            .split_inclusive(|&b| b == b'\n')
            .filter(|l| l.ends_with(b"\n"))
            .take(s.count)
            .map(<[u8]>::to_vec)
            .collect())
    }

    /// Replace segment `i` with `lines`, as a new file.
    fn replace_segment(&mut self, i: usize, lines: &[Vec<u8>], zst: bool) -> std::io::Result<()> {
        let first = self.segments[i].first;
        let seg = self.write_segment(first, lines, zst)?;
        let old = std::mem::replace(&mut self.segments[i], seg);
        self.obsolete.push(self.path(&old.file));
        if i + 1 == self.segments.len() {
            self.dirty_tail = false;
        }
        Ok(())
    }

    fn patch(&mut self, at: &[(usize, u64, Message)]) -> std::io::Result<()> {
        let mut i = 0;
        while i < at.len() {
            let seg = self
                .segments
                .iter()
                .position(|s| at[i].0 < s.first + s.count)
                .ok_or_else(|| std::io::Error::other("patch past the end of the log"))?;
            let (first, end, zst) = {
                let s = &self.segments[seg];
                (s.first, s.first + s.count, s.zst)
            };
            let mut lines = self.lines_of(seg)?;
            while i < at.len() && at[i].0 < end {
                let (idx, id, m) = &at[i];
                lines[idx - first] = encode(*id, m)?;
                self.ids[*idx] = *id;
                i += 1;
            }
            self.replace_segment(seg, &lines, zst)?;
        }
        Ok(())
    }

    /// Keep the first `n` messages.
    fn truncate(&mut self, n: usize) -> std::io::Result<()> {
        // Segments wholly at or past `n` go.
        while self.segments.last().is_some_and(|s| s.first >= n) {
            let s = self.segments.pop().unwrap();
            self.obsolete.push(self.path(&s.file));
        }
        if let Some(i) = self.segments.len().checked_sub(1) {
            let s = &self.segments[i];
            if s.first + s.count > n {
                let keep = n - s.first;
                let lines = self.lines_of(i)?;
                self.replace_segment(i, &lines[..keep], false)?;
            }
        }
        self.ids.truncate(n);
        self.dirty_tail = self.dirty_tail && !self.segments.is_empty();
        Ok(())
    }

    fn append(&mut self, lines: &[(u64, Message)]) -> std::io::Result<()> {
        if lines.is_empty() {
            return Ok(());
        }
        if self.dirty_tail
            && let Some(i) = self.segments.len().checked_sub(1)
            && !self.segments[i].zst
        {
            let clean = self.lines_of(i)?;
            self.replace_segment(i, &clean, false)?;
        }
        let mut pending: Vec<u8> = Vec::new();
        let mut file: Option<File> = None;
        for (id, m) in lines {
            let need_new = match self.segments.last() {
                None => true,
                Some(s) => s.zst || s.bytes >= SEGMENT_BYTES,
            };
            if need_new {
                if let Some(mut f) = file.take() {
                    f.write_all(&pending)?;
                    f.sync_data()?;
                    pending.clear();
                }
                let first = self.total();
                let seg = self.write_segment(first, &[], false)?;
                self.segments.push(seg);
            }
            let line = encode(*id, m)?;
            if file.is_none() {
                let s = self.segments.last().unwrap();
                file = Some(
                    fs::OpenOptions::new()
                        .append(true)
                        .open(self.path(&s.file))?,
                );
            }
            pending.extend_from_slice(&line);
            let s = self.segments.last_mut().unwrap();
            s.count += 1;
            s.bytes += line.len() as u64;
            self.ids.push(*id);
        }
        if let Some(mut f) = file {
            f.write_all(&pending)?;
            f.sync_data()?;
        }
        Ok(())
    }

    /// Compress every plain segment but the newest [`PLAIN_TAIL`].
    fn seal_cold(&mut self) -> std::io::Result<()> {
        let n = self.segments.len();
        for i in 0..n.saturating_sub(PLAIN_TAIL) {
            if !self.segments[i].zst {
                let lines = self.lines_of(i)?;
                self.replace_segment(i, &lines, true)?;
            }
        }
        Ok(())
    }

    /// Bytes on disk and plain, for /usage-style reports.
    pub fn sizes(&self) -> (u64, u64) {
        let disk = self
            .segments
            .iter()
            .filter_map(|s| fs::metadata(self.path(&s.file)).ok())
            .map(|m| m.len())
            .sum();
        (disk, self.segments.iter().map(|s| s.bytes).sum())
    }
}

fn read_raw(path: &Path, zst: bool) -> std::io::Result<Vec<u8>> {
    let mut raw = Vec::new();
    if zst {
        zstd::stream::read::Decoder::new(File::open(path)?)?.read_to_end(&mut raw)?;
    } else {
        File::open(path)?.read_to_end(&mut raw)?;
    }
    Ok(raw)
}

/// A segment's complete lines, and whether the file holds more than its
/// count (extra lines or a torn one).
fn read_segment(dir: &Path, s: &Segment) -> std::io::Result<(Vec<(u64, Message)>, bool)> {
    let path = dir.join(&s.file);
    let reader: Box<dyn Read> = if s.zst {
        Box::new(zstd::stream::read::Decoder::new(File::open(&path)?)?)
    } else {
        Box::new(File::open(&path)?)
    };
    let mut out = Vec::with_capacity(s.count);
    let mut extra = false;
    let mut r = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        if r.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        if out.len() >= s.count || !buf.ends_with(b"\n") {
            extra = true;
            break;
        }
        let line: LineIn = serde_json::from_slice(&buf).map_err(|e| {
            std::io::Error::other(format!("{} line {}: {e}", s.file, out.len() + 1))
        })?;
        out.push((line.id, line.m));
    }
    Ok((out, extra))
}

fn private_new(path: &Path) -> std::io::Result<File> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

/// Replace `path` with `data` atomically: a temp file, synced, renamed over
/// it, and the folder synced so that the rename itself is on disk.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut f = private_new(&tmp)?;
    f.write_all(data)?;
    f.sync_data()?;
    drop(f);
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent()
        && let Ok(d) = File::open(dir)
    {
        let _ = d.sync_all(); // best effort: some file systems refuse
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(text: &str) -> Message {
        Message {
            role: "user".into(),
            content: Some(text.into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
        }
    }

    fn texts(v: &[(u64, Message)]) -> Vec<String> {
        v.iter()
            .map(|(id, m)| format!("{id}:{}", m.content.as_deref().unwrap()))
            .collect()
    }

    /// Reopen the log from its committed state, as a restart would.
    fn reopen(log: &ConvLog) -> (ConvLog, Vec<(u64, Message)>) {
        ConvLog::open(log.dir.clone(), log.segments.clone(), log.generation).unwrap()
    }

    #[test]
    fn plans_follow_the_ids() {
        assert_eq!(plan(&[1, 2], &[1, 2, 3]), Plan::Append { from: 2 });
        assert_eq!(plan(&[1, 2], &[1, 2]), Plan::Append { from: 2 });
        assert_eq!(plan(&[], &[1]), Plan::Append { from: 0 });
        // 2 edited (fresh ID 9), 4 new.
        assert_eq!(
            plan(&[1, 2, 3], &[1, 9, 3, 4]),
            Plan::Patch {
                at: vec![1],
                from: 3
            }
        );
        // An insert shifts known IDs: rewrite from there.
        assert_eq!(plan(&[1, 2, 3], &[1, 7, 2, 3]), Plan::Rewrite { from: 1 });
        // A removal, a truncation.
        assert_eq!(plan(&[1, 2, 3], &[1, 3]), Plan::Rewrite { from: 1 });
        assert_eq!(plan(&[1, 2, 3], &[1]), Plan::Rewrite { from: 1 });
    }

    #[test]
    fn appends_patches_and_cuts_survive_a_reopen() {
        let d = tempfile::tempdir().unwrap();
        let mut log = ConvLog::new(d.path().join("conv"));
        let mut ids: Vec<u64> = vec![];
        let mut ms: Vec<Message> = vec![];
        let save = |log: &mut ConvLog, ids: &[u64], ms: &[Message]| {
            let p = plan(&log.ids, ids);
            log.apply(Change::of(&p, ids, ms)).unwrap();
            log.committed();
        };
        for i in 1..=5 {
            ids.push(i);
            ms.push(msg(&format!("m{i}")));
        }
        save(&mut log, &ids, &ms);
        assert_eq!(
            texts(&reopen(&log).1),
            ["1:m1", "2:m2", "3:m3", "4:m4", "5:m5"]
        );
        // Edit 3 in place, add 6.
        ids[2] = 30;
        ms[2] = msg("m3 edited");
        ids.push(6);
        ms.push(msg("m6"));
        save(&mut log, &ids, &ms);
        let back = reopen(&log).1;
        assert_eq!(back[2].0, 30);
        assert_eq!(texts(&back)[5], "6:m6");
        // Cut at 2 and write on.
        ids.truncate(2);
        ms.truncate(2);
        ids.push(40);
        ms.push(msg("new"));
        save(&mut log, &ids, &ms);
        assert_eq!(texts(&reopen(&log).1), ["1:m1", "2:m2", "40:new"]);
        // Only files the state names are left.
        let files: HashSet<String> = fs::read_dir(d.path().join("conv"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        let named: HashSet<String> = log.segments.iter().map(|s| s.file.clone()).collect();
        assert_eq!(files, named);
    }

    #[test]
    fn segments_roll_and_cold_ones_are_compressed() {
        let d = tempfile::tempdir().unwrap();
        let mut log = ConvLog::new(d.path().join("conv"));
        let big = "x".repeat(400_000); // ~11 lines per segment
        let ids: Vec<u64> = (1..=60).collect();
        let ms: Vec<Message> = ids.iter().map(|i| msg(&format!("{i}{big}"))).collect();
        log.apply(Change::of(&plan(&[], &ids), &ids, &ms)).unwrap();
        log.committed();
        let n = log.segments.len();
        assert!(n >= 5, "{n} segments");
        assert!(log.segments[..n - PLAIN_TAIL].iter().all(|s| s.zst));
        assert!(log.segments[n - PLAIN_TAIL..].iter().all(|s| !s.zst));
        let (disk, plain) = log.sizes();
        assert!(disk * 3 < plain, "{disk} of {plain}");
        // A patch inside a compressed segment, and the whole reads back.
        let mut ids2 = ids.clone();
        let mut ms2 = ms.clone();
        ids2[3] = 1000;
        ms2[3] = msg("patched");
        log.apply(Change::of(&plan(&log.ids, &ids2), &ids2, &ms2))
            .unwrap();
        log.committed();
        let back = reopen(&log).1;
        assert_eq!(back.len(), 60);
        assert_eq!(texts(&back[3..4]), ["1000:patched"]);
        assert_eq!(back[59].1, ms[59]);
    }

    #[test]
    fn a_torn_or_uncommitted_tail_is_not_read_and_is_rewritten() {
        let d = tempfile::tempdir().unwrap();
        let mut log = ConvLog::new(d.path().join("conv"));
        let ids = vec![1, 2];
        let ms = vec![msg("a"), msg("b")];
        log.apply(Change::of(&plan(&[], &ids), &ids, &ms)).unwrap();
        log.committed();
        let committed = log.segments.clone();
        // A crash: one more line appended but never committed, then half a line.
        let tail = log.dir.join(&committed[0].file);
        let mut f = fs::OpenOptions::new().append(true).open(&tail).unwrap();
        f.write_all(&encode(3, &msg("lost")).unwrap()).unwrap();
        f.write_all(b"{\"id\":4,\"m\":{\"ro").unwrap();
        drop(f);
        let (mut back, all) = ConvLog::open(log.dir.clone(), committed, log.generation).unwrap();
        assert_eq!(texts(&all), ["1:a", "2:b"]);
        // The next append starts from a clean file.
        let ids2 = vec![1, 2, 5];
        let ms2 = vec![msg("a"), msg("b"), msg("c")];
        back.apply(Change::of(&plan(&back.ids, &ids2), &ids2, &ms2))
            .unwrap();
        back.committed();
        assert_eq!(texts(&reopen(&back).1), ["1:a", "2:b", "5:c"]);
    }

    #[test]
    fn atomic_writes_replace_whole() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("state.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        assert!(!p.with_extension("tmp").exists());
    }
}
