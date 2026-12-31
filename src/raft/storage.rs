//! Raft's durable state (#23): the current term, the vote, and the log.
//!
//! Raft is only safe if a node never forgets what it promised. A node that
//! loses its vote can vote twice in one term and help elect two leaders; one
//! that loses log entries it acknowledged can make a committed write
//! disappear. So every write here is durable when it returns, and recovery
//! never quietly resets anything it can't read.
//!
//! On disk, in one directory:
//!
//! - `state`: the term and vote (plus a snapshot base for #27, and the id
//!   of the node it belongs to), one
//!   checksummed record, replaced atomically: written to `state.tmp`,
//!   fsynced, renamed over, then the directory synced.
//! - `log-<seq>.seg`: log segments. A header (magic, salt, sequence
//!   number, first index), then one **frame** per [`RaftStorage::append`]
//!   call: `[len u32][body crc u32][head crc u32][count u32]` and `count` entries of
//!   `[term u64][index u64][len u32][data]`. A frame is the unit of
//!   durability: if a crash tears it, anywhere, recovery drops it whole. It
//!   was never acknowledged, because `append` fsyncs before it returns.
//!
//! A segment with a higher sequence number overrides the entries of older
//! ones from its first index on. That is how truncating in the middle of a
//! frame stays crash-safe: the entries to keep are first written to a new
//! segment, and only then is the old tail removed. A crash in between
//! leaves both, and recovery lets the new one win.
//!
//! A process can die with a write still only in the OS's cache. The next
//! process reads it back as if it were safe, and a power loss then takes it
//! away. So [`RaftStorage::open`] makes everything it recovered durable
//! before anyone can act on it.
//!
//! For the newest segment that takes more than a sync. If its last fsync
//! failed, the kernel may have marked the lost bytes clean: they still read
//! back, and another fsync succeeds without storing them (#211). So recovery
//! writes that segment again and swaps the copy in. The older ones don't need
//! it: a failed fsync poisons the storage, which then starts no new segment.
//!
//! Callers must persist a higher term ([`RaftStorage::set_hard_state`])
//! before appending entries from it: an entry's term may not exceed the
//! stored term.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::env::{self, EnvFile, EnvLock, EnvRef};
use crate::record::{self, crc32, Corruption, Damage};

pub type NodeId = u64;
pub type Term = u64;
/// Log positions count from 1. Index 0 is "before the log".
pub type Index = u64;

/// What a node must never forget: the latest term it has seen, and whom it
/// voted for in that term.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HardState {
    pub term: Term,
    pub voted_for: Option<NodeId>,
}

/// One log entry. `data` is opaque here; #26 gives it meaning.
#[derive(Clone, PartialEq, Eq)]
pub struct Entry {
    pub term: Term,
    pub index: Index,
    pub data: Vec<u8>,
}

impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Entry {{ term: {}, index: {}, {} bytes }}",
            self.term,
            self.index,
            self.data.len()
        )
    }
}

const STATE_MAGIC: [u8; 8] = *b"YDBRAFTS";
const LOG_MAGIC: [u8; 8] = *b"YDBRAFTL";
// 2 added the node id
const STATE_VERSION: u32 = 2;
// magic, version, term, vote flag, vote, snapshot index, snapshot term,
// node id, crc
const STATE_LEN: usize = 8 + 4 + 8 + 1 + 8 + 8 + 8 + 8 + 4;
// record header (magic, salt, crc), then seq, first index and their crc
const SEG_HEADER: u64 = record::HEADER_LEN + 8 + 8 + 4;
const FRAME_HEAD: usize = 12;
const ENTRY_HEAD: usize = 8 + 8 + 4;
/// Largest frame body, and so the largest single `append`. A garbage length
/// is refused before anything is allocated.
pub const MAX_FRAME_BODY: usize = 16 << 20;

/// The size of the frame body that would hold `entries`.
pub(crate) fn frame_body(entries: &[Entry]) -> usize {
    let sizes = entries.iter().map(|e| ENTRY_HEAD + e.data.len());
    4 + sizes.sum::<usize>()
}

/// A segment past this size is closed and a new one started.
const SEGMENT_BYTES: u64 = 64 << 20;

/// A segment file.
struct Seg {
    path: PathBuf,
    salt: u32,
    first: Index,
    len: u64,
}

/// Where one entry lives.
#[derive(Clone, Copy)]
struct Meta {
    term: Term,
    seq: u64,
    // the start of its frame, and whether it is the frame's first entry
    frame: u64,
    first_in_frame: bool,
    data: u64,
    len: u32,
}

/// The durable state of one Raft node. Every method that writes is durable
/// when it returns Ok. After a failed write the storage is **poisoned**:
/// every later write fails, and the node must restart and recover, since
/// after a failed fsync nothing in memory can be trusted to match the disk.
pub struct RaftStorage {
    env: EnvRef,
    dir: PathBuf,
    id: NodeId,
    hard: HardState,
    // the snapshot the log starts after (#27); (0, 0) until then
    base: (Index, Term),
    segs: BTreeMap<u64, Seg>,
    // log[k] is the entry at index base.0 + 1 + k
    log: Vec<Meta>,
    active: Option<Box<dyn EnvFile>>,
    // held while open: two processes writing one directory could each
    // vote in the same term
    _lock: Box<dyn EnvLock>,
    poisoned: Option<(io::ErrorKind, String)>,
    segment_bytes: u64,
}

impl fmt::Debug for RaftStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RaftStorage")
            .field("dir", &self.dir)
            .field("id", &self.id)
            .field("hard", &self.hard)
            .field("first_index", &self.first_index())
            .field("last_index", &self.last_index())
            .field("segments", &self.segs.len())
            .field("poisoned", &self.poisoned.is_some())
            .finish()
    }
}

impl RaftStorage {
    /// Opens the storage in `dir`, creating it if it doesn't exist, and
    /// recovers: a torn last frame is dropped, overridden segment tails are
    /// removed. Anything else that doesn't read back cleanly is an error,
    /// never a reset: a node that starts over at term 0 could vote twice.
    ///
    /// The directory belongs to node `id` from its first open on. Opening it
    /// as another node is refused (InvalidInput, nothing written): the votes
    /// in it are not that node's.
    pub fn open(env: &EnvRef, dir: &Path, id: NodeId) -> io::Result<RaftStorage> {
        env.create_dir_all(dir)?;
        env.sync_dir(dir)?;
        let lock = env.lock_file(&dir.join("LOCK")).map_err(|e| {
            if e.kind() == io::ErrorKind::WouldBlock {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("raft directory is already open: {}", dir.display()),
                )
            } else {
                e
            }
        })?;
        let state = dir.join("state");
        let mut seg_files = BTreeMap::new();
        // from the listing: `exists` says no when it can't tell, and a node
        // taken for new starts over at term 0
        let mut has_state = false;
        for p in env.read_dir(dir)? {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            has_state |= name == "state";
            // only the exact name this code writes: `log-1.seg` or
            // `log-+1.seg` must not alias (and hide) `log-000…1.seg`
            if let Some(seq) = name
                .strip_prefix("log-")
                .and_then(|n| n.strip_suffix(".seg"))
                .filter(|n| n.len() == 20 && n.bytes().all(|c| c.is_ascii_digit()))
                .and_then(|n| n.parse::<u64>().ok())
            {
                seg_files.insert(seq, p);
            }
        }
        let mut s = RaftStorage {
            env: env.clone(),
            dir: dir.to_path_buf(),
            id,
            hard: HardState::default(),
            base: (0, 0),
            segs: BTreeMap::new(),
            log: Vec::new(),
            active: None,
            _lock: lock,
            poisoned: None,
            segment_bytes: SEGMENT_BYTES,
        };
        if has_state {
            let (owner, hard, base) = read_state(env, &state)?;
            if owner != id {
                return Err(invalid(format!(
                    "raft directory {} belongs to node {owner}, not node {id}",
                    dir.display()
                )));
            }
            s.hard = hard;
            s.base = base;
            // the process that wrote this may have died before its rename
            // was durable. Granting that vote again writes nothing, so it
            // has to be made durable here. This also clears a leftover
            // state.tmp, and syncs the segments' directory entries.
            s.write_state(hard, base)?;
        } else if seg_files.is_empty() {
            // a brand-new node: the state goes down before anything else, so
            // from here on a missing state file always means damage
            s.write_state(HardState::default(), (0, 0))?;
        } else {
            return Err(Corruption::detailed(
                &state,
                0,
                Damage::Missing,
                "the raft log exists but its state file is missing; refusing to start at \
                 term 0, which could vote twice in a term already voted in"
                    .to_string(),
            ));
        }
        let last_seq = seg_files.keys().next_back().copied();
        for (seq, path) in seg_files {
            s.load_segment(seq, path, Some(seq) == last_seq)?;
        }
        // the same for the log: a frame, or a cut, that was never fsynced.
        // Every segment, since a cut can be in any of them.
        for seg in s.segs.values() {
            env.open_rw(&seg.path)?.sync_all()?;
        }
        if let Some(seg) = s.segs.values().next_back() {
            s.active = Some(env.open_append(&seg.path)?);
        }
        Ok(s)
    }

    /// The node this directory belongs to.
    pub fn id(&self) -> NodeId {
        self.id
    }

    pub fn hard_state(&self) -> HardState {
        self.hard
    }

    /// Stores a new term and vote; durable when it returns. Call it before
    /// any reply that depends on it.
    ///
    /// Refuses (InvalidInput, nothing written) a term that goes down, and a
    /// different vote in the same term: storage is the last line against
    /// voting twice.
    pub fn set_hard_state(&mut self, hs: HardState) -> io::Result<()> {
        self.check_poison()?;
        if hs == self.hard {
            return Ok(());
        }
        if hs.term < self.hard.term {
            return Err(invalid(format!(
                "term going down from {} to {}",
                self.hard.term, hs.term
            )));
        }
        if hs.term == self.hard.term && self.hard.voted_for.is_some() {
            return Err(invalid(format!(
                "already voted for {:?} in term {}; can't change it to {:?}",
                self.hard.voted_for, hs.term, hs.voted_for
            )));
        }
        let base = self.base;
        let r = self.write_state(hs, base);
        self.poison_on_err(r)?;
        self.hard = hs;
        Ok(())
    }

    /// The first index still in the log (1 until snapshots, #27).
    pub fn first_index(&self) -> Index {
        self.base.0 + 1
    }

    /// The last index in the log; `first_index() - 1` when it's empty.
    pub fn last_index(&self) -> Index {
        self.base.0 + self.log.len() as u64
    }

    /// The term of the last entry, or of the snapshot base when the log is
    /// empty (0 for a new node).
    pub fn last_term(&self) -> Term {
        self.log.last().map_or(self.base.1, |m| m.term)
    }

    /// The term of the entry at `i`; the snapshot base's term at its index
    /// (0 at 0). `None` outside the log.
    pub fn term_at(&self, i: Index) -> Option<Term> {
        if i == self.base.0 {
            return Some(self.base.1);
        }
        self.meta(i).map(|m| m.term)
    }

    fn meta(&self, i: Index) -> Option<&Meta> {
        let k = i.checked_sub(self.base.0 + 1)?;
        self.log.get(usize::try_from(k).ok()?)
    }

    /// How many entries come before the first one of the term at `i`: the
    /// index just before that term's run. `None` where `term_at` is.
    pub(crate) fn before_term_of(&self, i: Index) -> Option<Index> {
        let term = self.term_at(i)?;
        // terms never go down along the log
        Some(self.base.0 + self.log.partition_point(|m| m.term < term) as u64)
    }

    /// Entries in `[lo, hi)`, stopping before they take more than `max_bytes`
    /// in a frame, headers included, but always at least one. `lo` must be in
    /// the log.
    pub fn entries(&self, lo: Index, hi: Index, max_bytes: usize) -> io::Result<Vec<Entry>> {
        if lo < self.first_index() || lo >= hi || hi > self.last_index() + 1 {
            return Err(invalid(format!(
                "entries [{lo}, {hi}) outside the log [{}, {}]",
                self.first_index(),
                self.last_index()
            )));
        }
        let mut out = Vec::new();
        let mut bytes = 0usize;
        let mut file: Option<(u64, Box<dyn EnvFile>)> = None;
        for i in lo..hi {
            let m = *self.meta(i).expect("in range");
            // the header counts too: a million empty entries are 20 MB, more
            // than a follower can append at once
            let size = ENTRY_HEAD + m.len as usize;
            if !out.is_empty() && bytes + size > max_bytes {
                break;
            }
            bytes += size;
            if file.as_ref().is_none_or(|(seq, _)| *seq != m.seq) {
                file = Some((m.seq, self.env.open_read(&self.segs[&m.seq].path)?));
            }
            let f = &mut file.as_mut().expect("just opened").1;
            f.seek(SeekFrom::Start(m.data))?;
            let mut data = vec![0u8; m.len as usize];
            f.read_exact(&mut data)?;
            out.push(Entry {
                term: m.term,
                index: i,
                data,
            });
        }
        Ok(out)
    }

    /// Appends `entries`, which must start at `last_index() + 1`, run on
    /// without gaps, never go down in term, and not pass the stored term.
    /// One frame, one fsync: durable when it returns. Refuses (InvalidInput,
    /// nothing written) anything else, and more than [`MAX_FRAME_BODY`].
    pub fn append(&mut self, entries: &[Entry]) -> io::Result<()> {
        self.check_poison()?;
        if entries.is_empty() {
            return Ok(());
        }
        self.check_entries(self.last_index(), self.last_term(), entries)?;
        let r = self.append_frame(entries);
        self.poison_on_err(r)
    }

    // What `append` refuses, for entries going after `prev` (of term
    // `prev_term`): checked before anything is written or truncated.
    fn check_entries(&self, prev: Index, prev_term: Term, entries: &[Entry]) -> io::Result<()> {
        let mut term = prev_term;
        for (want, e) in (prev + 1..).zip(entries) {
            if e.index != want {
                return Err(invalid(format!("entry {} where {want} was next", e.index)));
            }
            if e.term < term {
                return Err(invalid(format!(
                    "entry {} has term {}, below the previous {term}",
                    e.index, e.term
                )));
            }
            if e.term > self.hard.term {
                return Err(invalid(format!(
                    "entry {} has term {}, past the stored term {}: persist the term first",
                    e.index, e.term, self.hard.term
                )));
            }
            term = e.term;
        }
        let body = frame_body(entries);
        if body > MAX_FRAME_BODY {
            return Err(invalid(format!(
                "an append of {body} bytes is over the limit of {MAX_FRAME_BODY}; split it"
            )));
        }
        Ok(())
    }

    /// Raft's AppendEntries rule, in one call. `entries` go after `prev`
    /// (which must be in the log, or its base): ones already present with
    /// the same term are skipped; at the first conflict the log is
    /// truncated there; the rest are appended. An entry already present is
    /// never truncated just because a message arrived late.
    pub fn append_after(&mut self, prev: Index, entries: &[Entry]) -> io::Result<()> {
        self.check_poison()?;
        if prev < self.base.0 || prev > self.last_index() {
            return Err(invalid(format!(
                "prev {prev} is outside the log [{}, {}]",
                self.base.0,
                self.last_index()
            )));
        }
        for (k, e) in entries.iter().enumerate() {
            if e.index != prev + 1 + k as u64 {
                return Err(invalid(format!(
                    "entry {} where {} was next",
                    e.index,
                    prev + 1 + k as u64
                )));
            }
        }
        let new = entries
            .iter()
            .position(|e| self.term_at(e.index) != Some(e.term))
            .unwrap_or(entries.len());
        if new == entries.len() {
            return Ok(());
        }
        // refuse bad entries before the cut: a refused call changes nothing
        let at = entries[new].index;
        let at_term = self.term_at(at - 1).expect("prev is in the log");
        self.check_entries(at - 1, at_term, &entries[new..])?;
        if at <= self.last_index() {
            self.truncate_from(at)?;
        }
        self.append(&entries[new..])
    }

    /// Removes the entries from `i` on; durable when it returns. For
    /// resolving a conflict with the leader. Past the end it does nothing.
    pub fn truncate_from(&mut self, i: Index) -> io::Result<()> {
        self.check_poison()?;
        if i > self.last_index() {
            return Ok(());
        }
        if i < self.first_index() {
            return Err(invalid(format!(
                "can't truncate at {i}, before the log's first index {}",
                self.first_index()
            )));
        }
        let r = self.truncate_inner(i);
        self.poison_on_err(r)
    }

    fn truncate_inner(&mut self, i: Index) -> io::Result<()> {
        let m = *self.meta(i).expect("in range");
        if m.first_in_frame {
            // a clean cut at a frame: drop newer segments, newest first, then
            // shorten this one. Every step leaves a prefix of the old log.
            self.drop_after(m.seq, m.frame)?;
        } else {
            // the frame holds entries to keep before `i`, which the leader
            // may already count as stored. Write them to a new segment
            // first: once it is durable it overrides the old frame, so a
            // crash in the cleanup can't lose them.
            let frame_first = (self.base.0 + 1..i)
                .rev()
                .find(|&j| {
                    let mj = self.meta(j).expect("in range");
                    mj.seq == m.seq && mj.frame == m.frame && mj.first_in_frame
                })
                .expect("a frame has a first entry");
            let keep = self.entries(frame_first, i, usize::MAX)?;
            let k = (frame_first - self.base.0 - 1) as usize;
            self.log.truncate(k);
            let old: Vec<u64> = self.segs.range(m.seq..).map(|(s, _)| *s).collect();
            self.new_segment(frame_first)?;
            self.write_frame(&keep)?;
            // cleanup: the new segment already wins on recovery
            for seq in old.into_iter().rev() {
                if seq == m.seq {
                    self.cut_segment(seq, m.frame)?;
                } else {
                    self.remove_segment(seq)?;
                }
            }
            return Ok(());
        }
        let k = (i - self.base.0 - 1) as usize;
        self.log.truncate(k);
        Ok(())
    }

    // removes every segment after `seq`, then cuts `seq` at `at`
    fn drop_after(&mut self, seq: u64, at: u64) -> io::Result<()> {
        let newer: Vec<u64> = self.segs.range(seq + 1..).map(|(s, _)| *s).collect();
        for s in newer.into_iter().rev() {
            self.remove_segment(s)?;
        }
        self.cut_segment(seq, at)?;
        let path = self.segs[&seq].path.clone();
        self.active = Some(self.env.open_append(&path)?);
        Ok(())
    }

    fn cut_segment(&mut self, seq: u64, at: u64) -> io::Result<()> {
        let seg = self.segs.get_mut(&seq).expect("known segment");
        if seg.len > at {
            let f = self.env.open_rw(&seg.path)?;
            f.set_len(at)?;
            f.sync_all()?;
            seg.len = at;
        }
        // an emptied segment that is no longer the newest serves no purpose
        let newest = self.segs.keys().next_back() == Some(&seq);
        if at <= SEG_HEADER && !newest {
            self.remove_segment(seq)?;
        }
        Ok(())
    }

    fn remove_segment(&mut self, seq: u64) -> io::Result<()> {
        if let Some(seg) = self.segs.remove(&seq) {
            self.env.remove_file(&seg.path)?;
            self.env.sync_dir(&seg.path)?;
        }
        Ok(())
    }

    fn append_frame(&mut self, entries: &[Entry]) -> io::Result<()> {
        let body: usize = 4 + entries
            .iter()
            .map(|e| ENTRY_HEAD + e.data.len())
            .sum::<usize>();
        debug_assert!(body <= MAX_FRAME_BODY, "checked by check_entries");
        let roll = match self.segs.values().next_back() {
            None => true,
            Some(seg) if seg.len <= SEG_HEADER => seg.first != self.last_index() + 1,
            Some(seg) => seg.len + (FRAME_HEAD + body) as u64 > self.segment_bytes,
        };
        if roll {
            self.new_segment(self.last_index() + 1)?;
        }
        self.write_frame(entries)
    }

    // writes one frame to the newest segment and fsyncs it
    fn write_frame(&mut self, entries: &[Entry]) -> io::Result<()> {
        let (&seq, seg) = self.segs.iter_mut().next_back().expect("a segment");
        let start = seg.len;
        let frame = encode_frame(seg.salt, entries);
        let f = self.active.as_mut().expect("an active segment");
        f.write_all(&frame)?;
        f.sync_all()?;
        let mut off = start + (FRAME_HEAD + 4) as u64;
        for (k, e) in entries.iter().enumerate() {
            self.log.push(Meta {
                term: e.term,
                seq,
                frame: start,
                first_in_frame: k == 0,
                data: off + ENTRY_HEAD as u64,
                len: e.data.len() as u32,
            });
            off += (ENTRY_HEAD + e.data.len()) as u64;
        }
        seg.len = start + frame.len() as u64;
        Ok(())
    }

    // a new, synced, empty segment whose first entry will be `first`
    fn new_segment(&mut self, first: Index) -> io::Result<()> {
        let seq = match self.segs.keys().next_back() {
            None => 1,
            Some(s) => s.checked_add(1).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "raft segment numbers exhausted")
            })?,
        };
        let path = self.dir.join(format!("log-{seq:020}.seg"));
        let salt = record::new_salt(&*self.env);
        let mut head = record::header(LOG_MAGIC, salt).to_vec();
        let mut ids = Vec::with_capacity(16);
        ids.extend(seq.to_le_bytes());
        ids.extend(first.to_le_bytes());
        head.extend(&ids);
        head.extend(record::salted_crc(salt, &ids).to_le_bytes());
        {
            let mut f = self.env.create_truncate(&path)?;
            f.write_all(&head)?;
            f.sync_all()?;
        }
        self.env.sync_dir(&path)?;
        self.active = Some(self.env.open_append(&path)?);
        self.segs.insert(
            seq,
            Seg {
                path,
                salt,
                first,
                len: SEG_HEADER,
            },
        );
        Ok(())
    }

    fn write_state(&self, hs: HardState, base: (Index, Term)) -> io::Result<()> {
        let path = self.dir.join("state");
        let tmp = self.dir.join("state.tmp");
        {
            let mut f = self.env.create_truncate(&tmp)?;
            f.write_all(&encode_state(self.id, hs, base))?;
            f.sync_all()?;
        }
        self.env.rename(&tmp, &path)?;
        self.env.sync_dir(&path)
    }

    // Reads segment `seq` and adds its entries. Its first index may reach
    // back into older segments' entries: it overrides them.
    fn load_segment(&mut self, seq: u64, path: PathBuf, newest: bool) -> io::Result<()> {
        // a segment can't outgrow its limit by more than one frame
        let cap = SEGMENT_BYTES + SEG_HEADER + (FRAME_HEAD + MAX_FRAME_BODY) as u64;
        let mut bytes = Vec::new();
        self.env
            .open_read(&path)?
            .take(cap + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > cap {
            return Err(Corruption::error(&path, cap, Damage::BadLength));
        }
        let Some((salt, first)) = parse_seg_header(&bytes, seq) else {
            if newest && bytes.len() as u64 <= SEG_HEADER {
                // a crash while starting it: nothing in it was acknowledged
                self.env.remove_file(&path)?;
                self.env.sync_dir(&path)?;
                return Ok(());
            }
            return Err(Corruption::error(&path, 0, Damage::UnknownFormat));
        };
        if first < self.first_index() || first > self.last_index() + 1 {
            return Err(Corruption::detailed(
                &path,
                0,
                Damage::BadOrder,
                format!(
                    "segment starts at {first}, outside the log so far [{}, {}]",
                    self.first_index(),
                    self.last_index() + 1
                ),
            ));
        }
        // read and check its frames before changing anything on disk
        let mut frames = Vec::new();
        let mut off = SEG_HEADER as usize;
        while off < bytes.len() {
            match parse_frame(&bytes, off, salt) {
                Ok((items, next)) => {
                    frames.push((off as u64, items));
                    off = next;
                }
                Err(damage) => {
                    let torn = newest
                        && (off + 1..bytes.len()).all(|i| parse_frame(&bytes, i, salt).is_err());
                    if !torn {
                        return Err(Corruption::error(&path, off as u64, damage));
                    }
                    // a torn last frame: never acknowledged
                    break;
                }
            }
        }
        let overrides = first <= self.last_index();
        if !(overrides && frames.is_empty()) {
            let mut next = first;
            let mut term = self
                .term_at(first - 1)
                .expect("first is in or just past the log");
            for (frame, items) in &frames {
                for &(t, index, _, _) in items {
                    let bad =
                        |why: String| Corruption::detailed(&path, *frame, Damage::BadOrder, why);
                    if index != next {
                        return Err(bad(format!("entry {index} where {next} was next")));
                    }
                    if t < term {
                        return Err(bad(format!("entry {index}'s term {t} goes down")));
                    }
                    if t > self.hard.term {
                        return Err(bad(format!(
                            "entry {index}'s term {t} is past the stored term {}",
                            self.hard.term
                        )));
                    }
                    next += 1;
                    term = t;
                }
            }
            if overrides && !self.meta(first).expect("in range").first_in_frame {
                return Err(Corruption::detailed(
                    &path,
                    0,
                    Damage::BadOrder,
                    format!("segment {seq} overrides entry {first}, which starts no frame"),
                ));
            }
        }
        if overrides && frames.is_empty() {
            // a truncation that crashed before its copy was durable:
            // it never happened, and the older log stands
            self.env.remove_file(&path)?;
            self.env.sync_dir(&path)?;
            return Ok(());
        }
        if newest {
            // from the bytes that were just checked, without a torn tail
            env::write_tmp(&self.env, &path, &bytes[..off]).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "opening raft storage writes a copy of {}, which needs {off} bytes free: {e}",
                        path.display()
                    ),
                )
            })?;
            env::install_tmp(&self.env, &path)?;
        }
        if overrides {
            // this segment overrides the older ones from `first` on:
            // finish the truncation that wrote it. That removes the only
            // other copy of its entries, so it has to be durable first.
            self.env.open_rw(&path)?.sync_all()?;
            let m = *self.meta(first).expect("in range");
            self.log.truncate((first - self.base.0 - 1) as usize);
            let older: Vec<u64> = self.segs.range(m.seq..).map(|(s, _)| *s).collect();
            for s in older.into_iter().rev() {
                if s == m.seq && m.frame > SEG_HEADER {
                    let seg = self.segs.get_mut(&s).expect("known");
                    let f = self.env.open_rw(&seg.path)?;
                    f.set_len(m.frame)?;
                    f.sync_all()?;
                    seg.len = m.frame;
                } else {
                    self.remove_segment(s)?;
                }
            }
        }
        for (frame, items) in &frames {
            self.add_frame(&path, seq, *frame, items)?;
        }
        self.segs.insert(
            seq,
            Seg {
                path,
                salt,
                first,
                len: off as u64,
            },
        );
        Ok(())
    }

    fn add_frame(
        &mut self,
        path: &Path,
        seq: u64,
        frame: u64,
        items: &[(Term, Index, u64, u32)],
    ) -> io::Result<()> {
        for (k, &(term, index, data, len)) in items.iter().enumerate() {
            let bad = |why: String| Corruption::detailed(path, frame, Damage::BadOrder, why);
            if index != self.last_index() + 1 {
                return Err(bad(format!(
                    "entry {index} where {} was next",
                    self.last_index() + 1
                )));
            }
            if term < self.last_term() {
                return Err(bad(format!("entry {index}'s term {term} goes down")));
            }
            if term > self.hard.term {
                return Err(bad(format!(
                    "entry {index}'s term {term} is past the stored term {}",
                    self.hard.term
                )));
            }
            self.log.push(Meta {
                term,
                seq,
                frame,
                first_in_frame: k == 0,
                data,
                len,
            });
        }
        Ok(())
    }

    fn check_poison(&self) -> io::Result<()> {
        match &self.poisoned {
            Some((kind, msg)) => Err(io::Error::new(
                *kind,
                format!("raft storage is unusable after an earlier write failed ({msg}); restart to recover"),
            )),
            None => Ok(()),
        }
    }

    fn poison_on_err(&mut self, r: io::Result<()>) -> io::Result<()> {
        if let Err(e) = &r {
            self.poisoned = Some((e.kind(), e.to_string()));
            self.active = None;
        }
        r
    }

    #[cfg(test)]
    pub(crate) fn set_segment_bytes(&mut self, n: u64) {
        self.segment_bytes = n;
    }

    #[cfg(test)]
    pub(crate) fn segment_count(&self) -> usize {
        self.segs.len()
    }
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn encode_state(id: NodeId, hs: HardState, base: (Index, Term)) -> [u8; STATE_LEN] {
    let mut b = Vec::with_capacity(STATE_LEN);
    b.extend(STATE_MAGIC);
    b.extend(STATE_VERSION.to_le_bytes());
    b.extend(hs.term.to_le_bytes());
    b.push(hs.voted_for.is_some() as u8);
    b.extend(hs.voted_for.unwrap_or(0).to_le_bytes());
    b.extend(base.0.to_le_bytes());
    b.extend(base.1.to_le_bytes());
    b.extend(id.to_le_bytes());
    let crc = crc32(&b);
    b.extend(crc.to_le_bytes());
    b.try_into().expect("STATE_LEN")
}

fn read_state(env: &EnvRef, path: &Path) -> io::Result<(NodeId, HardState, (Index, Term))> {
    let mut b = Vec::new();
    env.open_read(path)?
        .take(STATE_LEN as u64 + 1)
        .read_to_end(&mut b)?;
    if b.len() != STATE_LEN {
        return Err(Corruption::error(path, 0, Damage::Truncated));
    }
    if b[..8] != STATE_MAGIC || u32_at(&b, 8) != STATE_VERSION {
        return Err(Corruption::error(path, 0, Damage::UnknownFormat));
    }
    if !record::crc_matches(u32_at(&b, STATE_LEN - 4), crc32(&b[..STATE_LEN - 4])) {
        return Err(Corruption::error(path, 0, Damage::Checksum));
    }
    let voted = match b[20] {
        0 => None,
        1 => Some(u64_at(&b, 21)),
        _ => return Err(Corruption::error(path, 20, Damage::BadBatch)),
    };
    let base = (u64_at(&b, 29), u64_at(&b, 37));
    if base != (0, 0) {
        // snapshots (#27) don't exist yet, so nothing writes a base
        return Err(Corruption::error(path, 29, Damage::UnknownFormat));
    }
    Ok((
        u64_at(&b, 45),
        HardState {
            term: u64_at(&b, 12),
            voted_for: voted,
        },
        base,
    ))
}

// (salt, first index), if the header is whole and names segment `seq`
fn parse_seg_header(b: &[u8], seq: u64) -> Option<(u32, Index)> {
    if (b.len() as u64) < SEG_HEADER {
        return None;
    }
    let h = record::HEADER_LEN as usize;
    let salt = record::parse_header(Path::new(""), &b[..h], LOG_MAGIC).ok()?;
    let ids = &b[h..h + 16];
    if !record::crc_matches(u32_at(b, h + 16), record::salted_crc(salt, ids))
        || u64_at(ids, 0) != seq
    {
        return None;
    }
    Some((salt, u64_at(ids, 8)))
}

fn encode_frame(salt: u32, entries: &[Entry]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend((entries.len() as u32).to_le_bytes());
    for e in entries {
        body.extend(e.term.to_le_bytes());
        body.extend(e.index.to_le_bytes());
        body.extend((e.data.len() as u32).to_le_bytes());
        body.extend(&e.data);
    }
    let mut out = Vec::with_capacity(FRAME_HEAD + body.len());
    out.extend((body.len() as u32).to_le_bytes());
    out.extend(record::salted_crc(salt, &body).to_le_bytes());
    let head = record::salted_crc(salt, &out);
    out.extend(head.to_le_bytes());
    out.extend(body);
    out
}

// The frame at `off`: its entries as (term, index, data offset, data
// length) and where the next frame starts. Lengths are bounded before the
// checksum is computed, so garbage is cheap to reject.
type FrameItems = Vec<(Term, Index, u64, u32)>;

fn parse_frame(b: &[u8], off: usize, salt: u32) -> Result<(FrameItems, usize), Damage> {
    let rest = b.len() - off;
    if rest < FRAME_HEAD {
        return Err(Damage::Truncated);
    }
    // the head's own salted checksum first: it costs 8 bytes, so scanning
    // every offset of a torn tail stays linear whatever the data holds
    if !record::crc_matches(
        u32_at(b, off + 8),
        record::salted_crc(salt, &b[off..off + 8]),
    ) {
        return Err(Damage::Checksum);
    }
    let len = u32_at(b, off) as usize;
    if !(4..=MAX_FRAME_BODY).contains(&len) {
        return Err(Damage::BadLength);
    }
    if rest - FRAME_HEAD < len {
        return Err(Damage::Truncated);
    }
    let body = &b[off + FRAME_HEAD..off + FRAME_HEAD + len];
    if !record::crc_matches(u32_at(b, off + 4), record::salted_crc(salt, body)) {
        return Err(Damage::Checksum);
    }
    let count = u32_at(body, 0) as usize;
    let mut items = Vec::with_capacity(count.min(len / ENTRY_HEAD));
    let mut p = 4;
    for _ in 0..count {
        if body.len() - p < ENTRY_HEAD {
            return Err(Damage::BadBatch);
        }
        let dlen = u32_at(body, p + 16) as usize;
        if body.len() - p - ENTRY_HEAD < dlen {
            return Err(Damage::BadBatch);
        }
        let data = (off + FRAME_HEAD + p + ENTRY_HEAD) as u64;
        items.push((u64_at(body, p), u64_at(body, p + 8), data, dlen as u32));
        p += ENTRY_HEAD + dlen;
    }
    if count == 0 || p != body.len() {
        return Err(Damage::BadBatch);
    }
    Ok((items, off + FRAME_HEAD + len))
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().expect("4 bytes"))
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().expect("8 bytes"))
}

#[cfg(test)]
mod qa_tests;
#[cfg(test)]
mod tests;
