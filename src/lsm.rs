use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::manifest::{self, Edit, Manifest, Version, MANIFEST_NAME};
use crate::memtable::{Lookup, MemTable};
use crate::merge::{memtable_source, EntryIter, MergeIter};
use crate::sstable::{sync_parent_dir, SSTable, TMP_SUFFIX};
use crate::wal::Wal;

/// The single log file written before WAL segments existed (#9). Replayed
/// first if present, and deleted by the first flush that commits.
const LEGACY_WAL: &str = "data.wal";

/// A segment is rotated once it holds this many bytes. Small under test so
/// the boundaries get crossed.
#[cfg(not(test))]
const SEGMENT_MAX: u64 = 1024 * 1024;
#[cfg(test)]
const SEGMENT_MAX: u64 = 4096;

fn segment_name(seq: u64) -> String {
    format!("wal-{seq:06}.log")
}

fn segment_seq(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    name.strip_prefix("wal-")?
        .strip_suffix(".log")?
        .parse()
        .ok()
}

fn utf8(path: &Path) -> io::Result<&str> {
    path.to_str().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "data directory is not valid utf-8",
        )
    })
}

// zero padded so a lexicographic sort matches a numeric one
fn sst_name(id: u64) -> String {
    format!("sst-{id:06}.sst")
}

// the counter has to survive a restart, so it is recovered from the highest
// filename on disk rather than started from zero - otherwise the first flush
// after reopening overwrites an existing table
fn sst_id(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let digits = name.strip_prefix("sst-")?.strip_suffix(".sst")?;
    digits.parse().ok()
}

fn is_tmp_table(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("sst-") && name.ends_with(TMP_SUFFIX))
}

/// Disk activity since the engine was opened, for measuring write and space
/// amplification. Logical bytes are what callers asked to store; the rest is
/// what the engine actually wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// key + value bytes passed to put and delete
    pub logical_bytes: u64,
    /// bytes appended to the write-ahead log
    pub wal_bytes: u64,
    /// bytes written to SSTables by flushes
    pub flush_bytes: u64,
    /// bytes written to SSTables by compactions
    pub compaction_bytes: u64,
    pub flushes: u64,
    pub compactions: u64,
    /// size of the SSTables live right now
    pub sstable_bytes: u64,
    /// memory held by the live SSTables' sparse indexes (#6)
    pub index_memory_bytes: u64,
}

impl Stats {
    /// Bytes written to disk per logical byte stored.
    pub fn write_amplification(&self) -> f64 {
        let disk = self.wal_bytes + self.flush_bytes + self.compaction_bytes;
        disk as f64 / self.logical_bytes.max(1) as f64
    }
}

pub struct LsmTree {
    dir: PathBuf,
    stats: Stats,
    wal: Wal,
    // sequence number of the segment `wal` writes to
    wal_seq: u64,
    // bytes written to segments already rotated away, for Stats
    retired_wal_bytes: u64,
    manifest: Manifest,
    memtable: MemTable,
    sstables: Vec<SSTable>, // newest first
    next_id: u64,
    // Keep the OS lock until after the WAL and tables have been dropped.
    // Never unlink LOCK: a new inode would allow two independent owners.
    _directory_lock: fs::File,
}

impl LsmTree {
    pub fn open(dir: &str) -> io::Result<LsmTree> {
        let dir = PathBuf::from(dir);
        fs::create_dir_all(&dir)?;

        // Acquire ownership before reading recovery state or opening the WAL.
        // The OS releases the lock on close or process death; the file remains.
        let directory_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("LOCK"))?;
        directory_lock.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("database directory is already open: {}", dir.display()),
            ),
            fs::TryLockError::Error(error) => error,
        })?;

        // Startup reads and checks everything before it writes anything, so
        // an open that fails partway leaves the directory exactly as it was.
        let mut on_disk = Vec::new();
        let mut tmp_tables = Vec::new();
        let mut segments = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if is_tmp_table(&path) {
                tmp_tables.push(path);
            } else if let Some(id) = sst_id(&path) {
                on_disk.push(id);
            } else if let Some(seq) = segment_seq(&path) {
                segments.push(seq);
            }
        }
        segments.sort_unstable();
        let highest_next = on_disk.iter().max().map_or(0, |highest| highest + 1);

        // The manifest, not the listing, says which tables are live (#8).
        // No manifest means a new directory or one written before it existed;
        // there every table on disk was installed by an atomic rename, so the
        // listing is the live set, and it becomes the first manifest.
        let manifest = Manifest::open(&dir)?;
        let version = match &manifest {
            Some(manifest) => manifest.version().clone(),
            None => Version {
                live: on_disk.iter().copied().collect(),
                next: highest_next,
                log: 0,
            },
        };

        let mut tables = Vec::new();
        for id in version.newest_first() {
            let path = dir.join(sst_name(id));
            let table = SSTable::open(&path).map_err(|e| match manifest {
                Some(_) => io::Error::new(
                    e.kind(),
                    format!(
                        "manifest lists {}, which can't be opened: {e}",
                        path.display()
                    ),
                ),
                None => e,
            })?;
            tables.push((id, table));
        }

        // Tables on disk that the manifest doesn't list. Every one was fully
        // written and fsynced before its atomic rename, so:
        // - below `next`, a committed compaction removed it: garbage.
        // - at or past `next`, its commit never landed. Either a flush whose
        //   data is still in the wal, or a compaction output that shadows its
        //   inputs correctly. Or a committed edit lost to bit rot in the
        //   manifest's last record, which looks the same as a torn tail. In
        //   every case adopting it reads correctly, and deleting it could lose
        //   a committed table, so it is adopted. One that won't open can only
        //   be disk damage (it was fsynced before its rename), and running
        //   without it could bring older values back, so open refuses.
        let mut garbage = Vec::new();
        let mut adopted = Vec::new();
        for &id in &on_disk {
            if version.live.contains(&id) {
                continue;
            }
            if id < version.next {
                garbage.push(id);
                continue;
            }
            match SSTable::open(&dir.join(sst_name(id))) {
                Ok(table) => {
                    adopted.push(id);
                    tables.push((id, table));
                }
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!(
                            "{} is newer than the manifest knows of and can't be opened \
                             (move it aside to open without it): {e}",
                            dir.join(sst_name(id)).display()
                        ),
                    ))
                }
            }
        }
        adopted.sort_unstable();
        tables.sort_unstable_by_key(|t| std::cmp::Reverse(t.0)); // newest first
        let sstables: Vec<SSTable> = tables.into_iter().map(|(_, t)| t).collect();

        // Rebuild whatever was in the memtable when the process died: every
        // segment the manifest still needs, oldest first. Segments below
        // `log` were made obsolete by a committed flush. Only the newest file
        // may end in a torn tail.
        let (obsolete, live_segments): (Vec<u64>, Vec<u64>) =
            segments.iter().partition(|&&seq| seq < version.log);
        let legacy = dir.join(LEGACY_WAL);
        let legacy_live = version.log == 0 && legacy.exists();
        let mut logs: Vec<PathBuf> = Vec::new();
        if legacy_live {
            logs.push(legacy.clone());
        }
        logs.extend(live_segments.iter().map(|&seq| dir.join(segment_name(seq))));
        let mut memtable = MemTable::new();
        for (i, path) in logs.iter().enumerate() {
            for entry in Wal::replay_segment(utf8(path)?, i + 1 == logs.len())? {
                match entry.value {
                    Some(value) => memtable.put(entry.key, value),
                    None => memtable.delete(&entry.key),
                }
            }
        }
        // Keep appending to the newest live segment while it has room (its
        // torn tail, if any, was just cut off); a fresh one otherwise. A new
        // segment per open would pile up files on a database that restarts
        // often without flushing.
        let wal_seq = match live_segments.last() {
            Some(&last) if fs::metadata(dir.join(segment_name(last)))?.len() < SEGMENT_MAX => last,
            Some(&last) => last + 1,
            None => segments.last().map_or(0, |last| last + 1).max(version.log),
        };

        // Everything checked out; now write. A .tmp table is a flush that
        // never finished (its data is still in the wal) and a MANIFEST.tmp is
        // a rewrite that never renamed.
        let mut manifest = match manifest {
            Some(mut manifest) => {
                manifest.repair_tail()?;
                manifest
            }
            None => Manifest::create(&dir, version.clone())?,
        };
        if let Some(&newest) = adopted.last() {
            eprintln!("manifest: adopting uncommitted tables {adopted:?}");
            manifest.append(&Edit {
                add: adopted.clone(),
                del: vec![],
                next: newest + 1,
                log: None,
            })?;
        }
        manifest.compact_log()?;

        let mut removed = manifest::remove_tmp(&dir)?;
        for path in &tmp_tables {
            fs::remove_file(path)?;
            removed = true;
        }
        for &id in &garbage {
            fs::remove_file(dir.join(sst_name(id)))?;
            removed = true;
        }
        for &seq in &obsolete {
            fs::remove_file(dir.join(segment_name(seq)))?;
            removed = true;
        }
        if !legacy_live && legacy.exists() {
            fs::remove_file(&legacy)?;
            removed = true;
        }
        if removed {
            sync_parent_dir(&dir.join(MANIFEST_NAME))?;
        }
        let next_id = manifest.version().next.max(highest_next);

        Ok(LsmTree {
            wal: Wal::open(utf8(&dir.join(segment_name(wal_seq)))?)?,
            wal_seq,
            retired_wal_bytes: 0,
            manifest,
            stats: Stats::default(),
            dir,
            memtable,
            sstables,
            next_id,
            _directory_lock: directory_lock,
        })
    }

    // the wal write returns only after sync_all, so reaching the memtable line
    // means the record is already on disk. A crash between them would lose a
    // write that was already acknowledged.
    // Starts a new segment for the writes that follow. The old one stays until
    // a flush commits past it.
    fn rotate_wal(&mut self) -> io::Result<()> {
        // a poisoned segment may end in a partial record; stay on it so it
        // remains the newest, where replay can cut that tail off
        if self.wal.is_poisoned() {
            return Err(io::Error::other(
                "the log failed an earlier write; reopen the database",
            ));
        }
        let wal = Wal::open(utf8(&self.dir.join(segment_name(self.wal_seq + 1)))?)?;
        self.retired_wal_bytes += self.wal.bytes_written();
        self.wal = wal;
        self.wal_seq += 1;
        Ok(())
    }

    // rotate before the write, not after, so a failed rotation is a failed
    // write rather than an acked one followed by an error
    fn rotate_if_full(&mut self) -> io::Result<()> {
        if self.wal.len() >= SEGMENT_MAX {
            self.rotate_wal()?;
        }
        Ok(())
    }

    pub fn put(&mut self, key: &str, value: &str) -> io::Result<()> {
        self.rotate_if_full()?;
        self.wal.put(key, value)?;
        self.stats.logical_bytes += (key.len() + value.len()) as u64;
        self.memtable.put(key.to_string(), value.to_string());
        self.flush_if_full()
    }

    // tombstones are writes too, so this can fill the memtable as well
    pub fn delete(&mut self, key: &str) -> io::Result<()> {
        self.rotate_if_full()?;
        self.wal.delete(key)?;
        self.stats.logical_bytes += key.len() as u64;
        self.memtable.delete(key);
        self.flush_if_full()
    }

    // Deleted has to stop the search. Falling through to an older layer that
    // still holds the key brings the deleted value back.
    pub fn get(&self, key: &str) -> io::Result<Option<String>> {
        match self.memtable.get(key) {
            Lookup::Found(value) => return Ok(Some(value)),
            Lookup::Deleted => return Ok(None),
            Lookup::NotFound => {}
        }

        for sstable in &self.sstables {
            match sstable.get(key)? {
                Lookup::Found(value) => return Ok(Some(value)),
                Lookup::Deleted => return Ok(None),
                Lookup::NotFound => {}
            }
        }

        Ok(None)
    }

    /// Sources in version order; callers select bounds before hiding tombstones.
    pub(crate) fn scan_merge(&self) -> io::Result<MergeIter<'_>> {
        let mut sources: Vec<EntryIter> = Vec::with_capacity(self.sstables.len() + 1);
        sources.push(memtable_source(&self.memtable));
        for sstable in &self.sstables {
            sources.push(Box::new(sstable.iter_entries()?));
        }
        Ok(MergeIter::new(sources))
    }

    /// Writes the memtable out as a new SSTable, then drops the log segments
    /// it covered.
    pub fn flush(&mut self) -> io::Result<()> {
        if self.memtable.is_empty() {
            return Ok(());
        }

        let id = self.next_id;
        let path = self.dir.join(sst_name(id));
        let sstable = SSTable::flush_from_memtable(&self.memtable, &path)?;
        self.next_id += 1;

        // A fresh segment first, so `log` can name it: everything older is in
        // this table. If the commit then fails, the old segments stay live and
        // the new one simply replays after them.
        self.rotate_wal()?;

        // the manifest edit is the commit: a crash before it leaves a table
        // that startup adopts, with the data also still in the wal
        self.manifest.append(&Edit {
            add: vec![id],
            del: vec![],
            next: self.next_id,
            log: Some(self.wal_seq),
        })?;
        self.stats.flushes += 1;
        self.stats.flush_bytes += sstable.file_len();
        self.sstables.insert(0, sstable);
        self.memtable.clear();

        // Committed: the older segments are obsolete. Deleted, never
        // truncated in place; one that fails to delete is cleaned up at open.
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let old = segment_seq(&path).is_some_and(|seq| seq < self.wal_seq)
                || path.file_name().is_some_and(|n| n == LEGACY_WAL);
            if old {
                if let Err(e) = fs::remove_file(&path) {
                    eprintln!("flush: {} left for startup to delete: {e}", path.display());
                }
            }
        }
        Ok(())
    }

    /// Merges every SSTable into one, keeping only the newest version of each
    /// key. The memtable is left alone.
    ///
    /// Merging everything is the simplest correct policy: with no older run
    /// left behind, every tombstone can be dropped. Leveled compaction (#10)
    /// rewrites far less data per pass but leaves more runs for reads to search,
    /// and has to check the levels below before it can drop a tombstone.
    pub fn compact(&mut self) -> io::Result<()> {
        if self.sstables.len() < 2 {
            return Ok(());
        }

        let id = self.next_id;
        let path = self.dir.join(sst_name(id));

        let mut sources: Vec<EntryIter> = Vec::with_capacity(self.sstables.len());
        for sstable in &self.sstables {
            sources.push(Box::new(sstable.iter_entries()?));
        }
        let mut merged = MergeIter::new(sources)
            .live()
            .map(|entry| entry.map(|(k, v)| (k, Some(v))))
            .peekable();

        // everything was deleted: an empty table would only cost an extra file
        let compacted = match merged.peek() {
            Some(_) => {
                let sstable = SSTable::write_sorted(merged, &path)?;
                self.next_id += 1;
                Some(sstable)
            }
            None => None,
        };

        // One edit swaps the whole set atomically: the merged table in, every
        // input out. A crash before it leaves the inputs live and the output an
        // orphan; after it, the inputs are orphans. Either way startup deletes
        // the leftovers, and no tombstone the merge dropped can be undone.
        // every live table was opened by its sst name, so this can't fail; if
        // it ever did, committing without that id would unlink a live table
        let old_ids = self
            .sstables
            .iter()
            .map(|t| {
                sst_id(t.path()).ok_or_else(|| {
                    io::Error::other(format!("not an sstable name: {}", t.path().display()))
                })
            })
            .collect::<io::Result<Vec<u64>>>()?;
        self.manifest.append(&Edit {
            add: compacted.iter().map(|_| id).collect(),
            del: old_ids,
            next: self.next_id,
            log: None,
        })?;
        self.stats.compactions += 1;
        self.stats.compaction_bytes += compacted.as_ref().map_or(0, SSTable::file_len);

        let old = std::mem::replace(&mut self.sstables, compacted.into_iter().collect());

        // committed: from here a failed unlink only leaves an orphan behind
        for table in &old {
            if let Err(e) = fs::remove_file(table.path()) {
                eprintln!(
                    "compaction: {} left for startup to delete: {e}",
                    table.path().display()
                );
            }
        }
        if let Err(e) = sync_parent_dir(&self.dir.join(MANIFEST_NAME)) {
            eprintln!("compaction: directory sync after unlink failed: {e}");
        }

        Ok(())
    }

    pub fn sstable_count(&self) -> usize {
        self.sstables.len()
    }

    pub fn stats(&self) -> Stats {
        Stats {
            wal_bytes: self.retired_wal_bytes + self.wal.bytes_written(),
            sstable_bytes: self.sstables.iter().map(SSTable::file_len).sum(),
            index_memory_bytes: self.sstables.iter().map(|t| t.index_memory() as u64).sum(),
            ..self.stats
        }
    }

    fn flush_if_full(&mut self) -> io::Result<()> {
        if self.memtable.is_full() {
            self.flush()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    // no tempfile crate, so directories are named by pid plus a counter
    fn temp_dir() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "youdahedb-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn open(dir: &Path) -> LsmTree {
        LsmTree::open(dir.to_str().unwrap()).expect("open failed")
    }

    #[test]
    fn write_then_read() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();

        assert_eq!(db.get("k").unwrap(), Some("v".to_string()));
        assert_eq!(db.get("missing").unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_finds_a_key_after_it_was_flushed() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();
        db.flush().unwrap();

        assert!(db.memtable.is_empty(), "flush must empty the memtable");
        assert_eq!(db.sstable_count(), 1);
        // the whole point of #3: this read has to reach disk
        assert_eq!(db.get("k").unwrap(), Some("v".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn newest_version_wins_across_layers() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "oldest").unwrap();
        db.flush().unwrap();
        db.put("k", "middle").unwrap();
        db.flush().unwrap();
        db.put("k", "newest").unwrap();

        assert_eq!(db.sstable_count(), 2);
        assert_eq!(db.get("k").unwrap(), Some("newest".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // the easiest bug in the read path: continuing past a tombstone into an
    // older sstable that still holds the value
    #[test]
    fn delete_in_memtable_hides_a_flushed_value() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();
        db.flush().unwrap();
        db.delete("k").unwrap();

        assert_eq!(db.get("k").unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flushed_tombstone_still_hides_an_older_value() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();
        db.flush().unwrap();
        db.delete("k").unwrap();
        db.flush().unwrap();

        assert_eq!(db.get("k").unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn put_after_delete_and_flush_revives_the_key() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v1").unwrap();
        db.delete("k").unwrap();
        db.flush().unwrap();
        db.put("k", "v2").unwrap();

        assert_eq!(db.get("k").unwrap(), Some("v2".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // dropping without a clean shutdown, then reopening - the wal is the only
    // thing standing between an unflushed write and losing it
    #[test]
    fn unflushed_writes_survive_a_reopen() {
        let dir = temp_dir();
        {
            let mut db = open(&dir);
            db.put("a", "1").unwrap();
            db.put("b", "2").unwrap();
            db.delete("a").unwrap();
        }

        let db = open(&dir);

        assert_eq!(db.get("a").unwrap(), None);
        assert_eq!(db.get("b").unwrap(), Some("2".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flushed_data_survives_a_reopen() {
        let dir = temp_dir();
        {
            let mut db = open(&dir);
            db.put("a", "1").unwrap();
            db.flush().unwrap();
            db.put("b", "2").unwrap();
        }

        let db = open(&dir);

        assert_eq!(db.sstable_count(), 1);
        assert_eq!(db.get("a").unwrap(), Some("1".to_string()));
        assert_eq!(db.get("b").unwrap(), Some("2".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // if reopening loaded them oldest-first, this returns the stale value
    #[test]
    fn reopen_loads_sstables_newest_first() {
        let dir = temp_dir();
        {
            let mut db = open(&dir);
            db.put("k", "old").unwrap();
            db.flush().unwrap();
            db.put("k", "new").unwrap();
            db.flush().unwrap();
        }

        let db = open(&dir);

        assert_eq!(db.sstable_count(), 2);
        assert_eq!(db.get("k").unwrap(), Some("new".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // a fresh counter would overwrite sst-000000 and lose the first table
    #[test]
    fn flush_after_reopen_does_not_overwrite_an_existing_table() {
        let dir = temp_dir();
        {
            let mut db = open(&dir);
            db.put("a", "1").unwrap();
            db.flush().unwrap();
        }

        let mut db = open(&dir);
        db.put("b", "2").unwrap();
        db.flush().unwrap();

        assert_eq!(db.sstable_count(), 2);
        assert_eq!(db.get("a").unwrap(), Some("1".to_string()));
        assert_eq!(db.get("b").unwrap(), Some("2".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // a crash mid-flush leaves a half-written table behind. It must not stop
    // the directory from opening, and the write it held must come back from
    // the wal instead
    #[test]
    fn a_half_written_table_from_a_crashed_flush_is_ignored_on_open() {
        let dir = temp_dir();
        {
            let mut db = open(&dir);
            db.put("a", "1").unwrap();
            db.flush().unwrap();
            db.put("b", "2").unwrap();
        }

        // what a kill between File::create and the footer write leaves behind
        let partial = dir.join(format!("{}{TMP_SUFFIX}", sst_name(1)));
        fs::write(&partial, [7u8; 5]).unwrap();

        let mut db = open(&dir);

        assert!(!partial.exists(), "leftover .tmp should be deleted");
        assert_eq!(db.sstable_count(), 1);
        assert_eq!(db.get("a").unwrap(), Some("1".to_string()));
        assert_eq!(db.get("b").unwrap(), Some("2".to_string()));

        db.flush().unwrap();
        assert_eq!(db.sstable_count(), 2);
        assert_eq!(db.get("b").unwrap(), Some("2".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flush_leaves_no_tmp_file_behind() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();
        db.flush().unwrap();

        let names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.contains(&sst_name(0)));
        assert!(!names.iter().any(|n| n.ends_with(TMP_SUFFIX)), "{names:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flushing_an_empty_memtable_writes_nothing() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.flush().unwrap();

        assert_eq!(db.sstable_count(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scan_merges_layers_in_order_and_hides_tombstones() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("b", "old").unwrap();
        db.put("d", "4").unwrap();
        db.flush().unwrap();
        db.put("a", "1").unwrap();
        db.put("b", "new").unwrap();
        db.delete("d").unwrap();

        let out: Vec<_> = db
            .scan_merge()
            .unwrap()
            .live()
            .map(|e| e.unwrap())
            .collect();

        assert_eq!(
            out,
            vec![
                ("a".to_string(), "1".to_string()),
                ("b".to_string(), "new".to_string()),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn memtable_filling_up_flushes_on_its_own() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.memtable = MemTable::with_capacity(16);

        for i in 0..10 {
            db.put(&format!("key{i}"), "value").unwrap();
        }

        assert!(
            db.sstable_count() > 0,
            "writes should have triggered a flush"
        );
        assert_eq!(db.get("key0").unwrap(), Some("value".to_string()));
        assert_eq!(db.get("key9").unwrap(), Some("value".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // every live key and value, read through the same path users see
    fn snapshot(db: &LsmTree) -> Vec<(String, String)> {
        db.scan_merge()
            .unwrap()
            .live()
            .map(|e| e.unwrap())
            .collect()
    }

    fn sst_files(dir: &Path) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| sst_id(p).is_some())
            .collect();
        files.sort();
        files
    }

    #[test]
    fn compaction_keeps_only_the_newest_version() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "old").unwrap();
        db.flush().unwrap();
        db.put("k", "new").unwrap();
        db.flush().unwrap();

        db.compact().unwrap();

        assert_eq!(db.sstable_count(), 1);
        assert_eq!(db.get("k").unwrap(), Some("new".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // the tombstone is dropped, so if the older value made it into the merged
    // table there would be nothing left to hide it
    #[test]
    fn compaction_does_not_resurrect_a_deleted_key() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("gone", "v").unwrap();
        db.put("kept", "v").unwrap();
        db.flush().unwrap();
        db.delete("gone").unwrap();
        db.flush().unwrap();

        db.compact().unwrap();
        assert_eq!(db.get("gone").unwrap(), None);
        drop(db);

        let db = open(&dir);
        assert_eq!(db.get("gone").unwrap(), None);
        assert_eq!(db.get("kept").unwrap(), Some("v".to_string()));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compaction_drops_superseded_versions_and_tombstones_from_disk() {
        let dir = temp_dir();
        let mut db = open(&dir);

        for round in 0..3 {
            db.put("a", &format!("a{round}")).unwrap();
            db.put("b", &format!("b{round}")).unwrap();
            db.flush().unwrap();
        }
        db.delete("b").unwrap();
        db.flush().unwrap();

        db.compact().unwrap();

        let entries: Vec<_> = db.sstables[0]
            .iter_entries()
            .unwrap()
            .map(|e| e.unwrap())
            .collect();
        assert_eq!(entries, vec![("a".to_string(), Some("a2".to_string()))]);
        fs::remove_dir_all(&dir).unwrap();
    }

    // the invariant that matters: compaction is invisible to readers
    #[test]
    fn reads_are_identical_before_and_after_compaction() {
        let dir = temp_dir();
        let mut db = open(&dir);

        for round in 0..5 {
            for i in 0..20 {
                let key = format!("key{i:02}");
                match (i + round) % 4 {
                    0 => db.delete(&key).unwrap(),
                    _ => db.put(&key, &format!("r{round}")).unwrap(),
                }
            }
            db.flush().unwrap();
        }
        // unflushed writes sit above the compacted table and must still win
        db.put("key00", "memtable").unwrap();
        db.delete("key01").unwrap();

        let before = snapshot(&db);
        let gets_before: Vec<_> = (0..20)
            .map(|i| db.get(&format!("key{i:02}")).unwrap())
            .collect();

        db.compact().unwrap();
        assert_eq!(db.sstable_count(), 1);
        assert_eq!(snapshot(&db), before);
        let gets_after: Vec<_> = (0..20)
            .map(|i| db.get(&format!("key{i:02}")).unwrap())
            .collect();
        assert_eq!(gets_after, gets_before);
        drop(db);

        let db = open(&dir);
        assert_eq!(snapshot(&db), before);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compacting_only_deleted_keys_leaves_no_tables() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("k", "v").unwrap();
        db.flush().unwrap();
        db.delete("k").unwrap();
        db.flush().unwrap();

        db.compact().unwrap();

        assert_eq!(db.sstable_count(), 0);
        assert!(sst_files(&dir).is_empty());
        assert_eq!(db.get("k").unwrap(), None);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compaction_after_reopen_does_not_overwrite_an_existing_table() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("a", "1").unwrap();
        db.flush().unwrap();
        db.put("b", "2").unwrap();
        db.flush().unwrap();
        db.compact().unwrap();
        db.put("c", "3").unwrap();
        db.flush().unwrap();
        drop(db);

        let mut db = open(&dir);
        db.compact().unwrap();
        assert_eq!(snapshot(&db).len(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    // Simulates a crash at every point in the cleanup: the merged table is
    // installed, and some newest-first suffix of the old tables is still on
    // disk because deletion runs oldest-first. Every one of those states has to
    // read the same as the finished compaction.
    #[test]
    fn a_crash_partway_through_cleanup_does_not_resurrect_anything() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.put("dead", "v").unwrap();
        db.put("live", "old").unwrap();
        db.flush().unwrap();
        db.put("live", "new").unwrap();
        db.flush().unwrap();
        db.delete("dead").unwrap();
        db.flush().unwrap();

        let old_files = sst_files(&dir); // oldest first
        let saved: Vec<Vec<u8>> = old_files.iter().map(|p| fs::read(p).unwrap()).collect();
        let expected = snapshot(&db);

        db.compact().unwrap();
        drop(db);

        for survivors in 0..=old_files.len() {
            let first_survivor = old_files.len() - survivors;
            for (path, bytes) in old_files.iter().zip(&saved).skip(first_survivor) {
                fs::write(path, bytes).unwrap();
            }

            let db = open(&dir);
            assert_eq!(
                snapshot(&db),
                expected,
                "{survivors} old table(s) left behind"
            );
            assert_eq!(db.get("dead").unwrap(), None);
            drop(db);

            for path in &old_files {
                let _ = fs::remove_file(path);
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn compacting_one_table_or_none_is_a_no_op() {
        let dir = temp_dir();
        let mut db = open(&dir);

        db.compact().unwrap();
        assert_eq!(db.sstable_count(), 0);

        db.put("k", "v").unwrap();
        db.flush().unwrap();
        let files = sst_files(&dir);
        db.compact().unwrap();
        assert_eq!(sst_files(&dir), files);
        fs::remove_dir_all(&dir).unwrap();
    }

    // stats count what callers stored against what reached disk, and the
    // byte counts match the files actually on disk
    #[test]
    fn stats_track_logical_and_disk_bytes() {
        let dir = temp_dir();
        let mut db = open(&dir);
        let opened = db.stats();
        assert_eq!(opened.logical_bytes, 0);
        assert_eq!(opened.wal_bytes, crate::record::HEADER_LEN);

        db.put("a", "12345").unwrap();
        db.delete("bb").unwrap();
        let s = db.stats();
        assert_eq!(s.logical_bytes, 1 + 5 + 2);
        assert_eq!(
            s.wal_bytes,
            fs::metadata(dir.join(segment_name(0))).unwrap().len()
        );
        assert!(s.write_amplification() > 1.0);

        db.flush().unwrap();
        db.put("c", "3").unwrap();
        db.flush().unwrap();
        let s = db.stats();
        assert_eq!(s.flushes, 2);
        assert_eq!(s.flush_bytes, s.sstable_bytes);

        db.compact().unwrap();
        let s = db.stats();
        assert_eq!(s.compactions, 1);
        let on_disk: u64 = db
            .sstables
            .iter()
            .map(|t| fs::metadata(t.path()).unwrap().len())
            .sum();
        assert_eq!(s.sstable_bytes, on_disk);
        assert_eq!(s.compaction_bytes, on_disk);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn copy_table(dir: &Path, from: u64, to: u64) {
        fs::copy(dir.join(sst_name(from)), dir.join(sst_name(to))).unwrap();
    }

    // crash after a flush wrote its table but before the manifest edit: the
    // table is an orphan, and its data is still in the wal
    #[test]
    fn uncommitted_flush_is_adopted_and_wal_data_survives() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.flush().unwrap();
        db.put("b", "2").unwrap();
        drop(db);
        copy_table(&dir, 0, 1); // table 1 never got its manifest edit

        let mut db = open(&dir);
        assert_eq!(db.sstable_count(), 2, "adopted: it may hold committed data");
        assert_eq!(db.get("a").unwrap(), Some("1".into()));
        assert_eq!(db.get("b").unwrap(), Some("2".into()));
        db.flush().unwrap(); // and the next id doesn't collide
        drop(db);
        assert_eq!(open(&dir).sstable_count(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    // crash after the compaction commit but before the inputs were unlinked:
    // the inputs are orphans, and the tombstone the merge dropped must not
    // let the old value come back
    #[test]
    fn committed_compaction_leftovers_are_deleted_without_resurrection() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("k", "old").unwrap();
        db.flush().unwrap();
        db.delete("k").unwrap();
        db.flush().unwrap();
        let saved: Vec<_> = [0, 1]
            .iter()
            .map(|&i| fs::read(dir.join(sst_name(i))).unwrap())
            .collect();
        db.compact().unwrap();
        assert_eq!(db.sstable_count(), 0, "everything was deleted");
        drop(db);
        for (i, bytes) in saved.iter().enumerate() {
            fs::write(dir.join(sst_name(i as u64)), bytes).unwrap(); // the unlinks never happened
        }

        let db = open(&dir);
        assert_eq!(db.get("k").unwrap(), None);
        assert!(!dir.join(sst_name(0)).exists() && !dir.join(sst_name(1)).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    // crash mid-compaction, before the commit: the inputs stay live and the
    // half-made output is deleted
    #[test]
    fn uncommitted_compaction_keeps_the_pre_compaction_set() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("k", "old").unwrap();
        db.flush().unwrap();
        db.put("k", "new").unwrap();
        db.flush().unwrap();
        drop(db);
        copy_table(&dir, 1, 2); // the merged output {k: new}, never committed

        let mut db = open(&dir);
        assert_eq!(db.get("k").unwrap(), Some("new".into()));
        assert!(dir.join(sst_name(0)).exists() && dir.join(sst_name(1)).exists());
        db.compact().unwrap(); // and the next compaction tidies up
        assert_eq!(db.sstable_count(), 1);
        assert_eq!(db.get("k").unwrap(), Some("new".into()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // a directory written before the manifest existed is adopted as-is
    #[test]
    fn directory_without_a_manifest_is_upgraded() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::remove_file(dir.join(MANIFEST_NAME)).unwrap();

        let db = open(&dir);
        assert_eq!(db.get("a").unwrap(), Some("1".into()));
        assert!(dir.join(MANIFEST_NAME).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    // a live table that's gone is an error, never silently skipped
    #[test]
    fn missing_live_table_refuses_to_open() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::remove_file(dir.join(sst_name(0))).unwrap();
        let err = LsmTree::open(dir.to_str().unwrap()).err().unwrap();
        assert!(err.to_string().contains("manifest lists"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    // ---- QA adversarial tests (issue #8) ----

    fn qa_sst_files(dir: &Path) -> std::collections::BTreeSet<u64> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| sst_id(&e.unwrap().path()))
            .collect()
    }

    fn qa_assert_no_stray(dir: &Path, db: &LsmTree, ctx: &str) {
        let live = db.manifest.version().live.clone();
        assert_eq!(
            qa_sst_files(dir),
            live,
            "{ctx}: sst files on disk != manifest live set"
        );
        let open_ids: std::collections::BTreeSet<u64> = db
            .sstables
            .iter()
            .filter_map(|t| sst_id(t.path()))
            .collect();
        assert_eq!(open_ids, live, "{ctx}: open tables != manifest live set");
        for e in fs::read_dir(dir).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            assert!(
                !name.ends_with(".tmp") && !name.ends_with(TMP_SUFFIX),
                "{ctx}: stray temp file {name}"
            );
        }
    }

    // (a) many flush/compact cycles with a reopen after each: data matches a
    // model, and the directory holds exactly the manifest's live tables
    #[test]
    fn qa_many_flush_compact_reopen_cycles_leave_no_strays() {
        let dir = temp_dir();
        let mut model: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for cycle in 0..25u32 {
            let mut db = open(&dir);
            qa_assert_no_stray(&dir, &db, &format!("cycle {cycle} after reopen"));
            for (k, v) in &model {
                assert_eq!(
                    db.get(k).unwrap().as_ref(),
                    Some(v),
                    "cycle {cycle} key {k}"
                );
            }
            for i in 0..8u32 {
                let k = format!("k{}", (cycle * 3 + i) % 20);
                if (cycle + i) % 5 == 0 {
                    db.delete(&k).unwrap();
                    model.remove(&k);
                } else {
                    let v = format!("v{cycle}-{i}");
                    db.put(&k, &v).unwrap();
                    model.insert(k, v);
                }
            }
            db.flush().unwrap();
            if cycle % 3 == 2 {
                db.compact().unwrap();
            }
            if cycle % 4 == 1 {
                db.put("unflushed", &cycle.to_string()).unwrap(); // stays in the wal
                model.insert("unflushed".into(), cycle.to_string());
            }
            qa_assert_no_stray(&dir, &db, &format!("cycle {cycle} before drop"));
        }
        let db = open(&dir);
        for k in (0..20).map(|i| format!("k{i}")) {
            assert_eq!(db.get(&k).unwrap(), model.get(&k).cloned(), "final {k}");
        }
        qa_assert_no_stray(&dir, &db, "final");
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    // (b) every single-byte corruption of a multi-edit MANIFEST: open either
    // succeeds with the full live set and all data, or errors without
    // deleting any sst file
    #[test]
    fn qa_corrupt_manifest_byte_never_loses_a_committed_table() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for i in 0..3 {
            db.put(&format!("k{i}"), &format!("v{i}")).unwrap();
            db.flush().unwrap(); // wal cleared each time: the data is only in sst-i
        }
        drop(db);
        let saved: Vec<(PathBuf, Vec<u8>)> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap() != "LOCK")
            .map(|p| {
                let b = fs::read(&p).unwrap();
                (p, b)
            })
            .collect();
        let man = dir.join(MANIFEST_NAME);
        let pristine = fs::read(&man).unwrap();
        let mut failures = Vec::new();
        for i in 0..pristine.len() {
            for (p, b) in &saved {
                fs::write(p, b).unwrap();
            }
            let _ = fs::remove_file(dir.join("MANIFEST.tmp"));
            let mut bad = pristine.clone();
            bad[i] ^= 0xFF;
            fs::write(&man, &bad).unwrap();
            match LsmTree::open(dir.to_str().unwrap()) {
                Ok(db) => {
                    let live = db.manifest.version().live.clone();
                    let reads: Vec<_> = (0..3).map(|k| db.get(&format!("k{k}")).unwrap()).collect();
                    let ok = live == [0, 1, 2].into_iter().collect()
                        && reads
                            .iter()
                            .enumerate()
                            .all(|(k, r)| r == &Some(format!("v{k}")));
                    if !ok {
                        failures.push(format!(
                            "byte {i}/{}: open Ok but live={live:?} reads={reads:?} on_disk={:?}",
                            pristine.len(),
                            qa_sst_files(&dir)
                        ));
                    }
                }
                Err(_) => {
                    for id in 0..3u64 {
                        if !dir.join(sst_name(id)).exists() {
                            failures.push(format!("byte {i}: open Err but deleted sst {id}"));
                        }
                    }
                }
            }
        }
        assert!(
            failures.is_empty(),
            "{} bad outcomes:\n{}",
            failures.len(),
            failures.join("\n")
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    // (c) a MANIFEST.tmp from a rewrite that crashed before its rename -
    // here a well-formed manifest naming a different (empty) live set - is
    // deleted at open, and the real MANIFEST decides the live set
    #[test]
    fn qa_leftover_manifest_tmp_is_ignored_and_deleted() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.flush().unwrap();
        db.put("b", "2").unwrap();
        db.flush().unwrap();
        drop(db);
        let other = temp_dir();
        fs::create_dir_all(&other).unwrap();
        drop(Manifest::create(&other, Version::default()).unwrap());
        for tmp in [
            fs::read(other.join(MANIFEST_NAME)).unwrap(),
            b"\x00garbage\xff".to_vec(),
        ] {
            fs::write(dir.join("MANIFEST.tmp"), &tmp).unwrap();
            let db = open(&dir);
            assert!(
                !dir.join("MANIFEST.tmp").exists(),
                "MANIFEST.tmp not deleted"
            );
            assert_eq!(db.sstable_count(), 2);
            assert_eq!(db.get("a").unwrap(), Some("1".into()));
            assert_eq!(db.get("b").unwrap(), Some("2".into()));
            qa_assert_no_stray(&dir, &db, "after tmp");
        }
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&other).unwrap();
    }

    // (d) a garbage sst-000099.sst next to a valid manifest is deleted at
    // open, and later flushes don't collide with anything
    #[test]
    fn qa_stray_garbage_sst_refuses_open_until_moved_aside() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("a", "1").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::write(dir.join(sst_name(99)), b"not an sstable at all").unwrap();

        // newer than the manifest and unreadable: only disk damage makes
        // that, so open refuses rather than run without it
        let err = LsmTree::open(dir.to_str().unwrap()).err().unwrap();
        assert!(err.to_string().contains("move it aside"), "{err}");
        fs::rename(dir.join(sst_name(99)), dir.join("sst-000099.bad")).unwrap();
        let mut db = open(&dir);
        db.put("b", "2").unwrap();
        db.flush().unwrap();
        db.put("c", "3").unwrap();
        db.flush().unwrap();
        qa_assert_no_stray(&dir, &db, "after flushes");
        drop(db);
        let db = open(&dir);
        for (k, v) in [("a", "1"), ("b", "2"), ("c", "3")] {
            assert_eq!(db.get(k).unwrap(), Some(v.into()));
        }
        assert_eq!(db.sstable_count(), 3);
        qa_assert_no_stray(&dir, &db, "after reopen");
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn segments_on_disk(dir: &Path) -> Vec<u64> {
        let mut seqs: Vec<u64> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| segment_seq(&e.unwrap().path()))
            .collect();
        seqs.sort_unstable();
        seqs
    }

    // enough writes to cross several segment boundaries, then a reopen
    #[test]
    fn recovery_reads_every_segment_in_order() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for i in 0..400 {
            db.put(&format!("k{}", i % 50), &format!("v{i}")).unwrap();
        }
        drop(db);
        assert!(
            segments_on_disk(&dir).len() > 2,
            "{:?}",
            segments_on_disk(&dir)
        );

        let db = open(&dir);
        for k in 0..50 {
            // the last write to k{k} was i = 350 + k: order across segments held
            assert_eq!(
                db.get(&format!("k{k}")).unwrap(),
                Some(format!("v{}", 350 + k))
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn flush_deletes_the_segments_it_covered() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for i in 0..200 {
            db.put(&format!("k{i}"), "some value").unwrap();
        }
        let before = segments_on_disk(&dir);
        assert!(before.len() > 1);
        db.flush().unwrap();
        let after = segments_on_disk(&dir);
        assert_eq!(
            after,
            vec![before.last().unwrap() + 1],
            "only the fresh segment is left"
        );
        assert_eq!(
            fs::metadata(dir.join(segment_name(after[0])))
                .unwrap()
                .len(),
            16
        );
        drop(db);
        assert_eq!(open(&dir).get("k7").unwrap(), Some("some value".into()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // crash after a flush committed but before its old segments were deleted:
    // they must not be replayed over newer data
    #[test]
    fn obsolete_segment_left_by_a_crash_is_not_replayed() {
        let dir = temp_dir();
        let mut db = open(&dir);
        db.put("k", "old").unwrap();
        let first = fs::read(dir.join(segment_name(0))).unwrap();
        db.flush().unwrap();
        db.put("k", "new").unwrap();
        db.flush().unwrap();
        drop(db);
        fs::write(dir.join(segment_name(0)), first).unwrap(); // the delete never happened

        let db = open(&dir);
        assert_eq!(db.get("k").unwrap(), Some("new".into()));
        assert!(!dir.join(segment_name(0)).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    // only the newest segment can be torn by a crash; an older one with a torn
    // tail has later writes behind the damage
    #[test]
    fn torn_tail_in_an_older_segment_refuses_to_open() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for i in 0..200 {
            db.put(&format!("k{i}"), "some value").unwrap();
        }
        drop(db);
        let path = dir.join(segment_name(0));
        let len = fs::metadata(&path).unwrap().len();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(len - 3)
            .unwrap();
        let before = fs::read(&path).unwrap();

        assert!(LsmTree::open(dir.to_str().unwrap()).is_err());
        assert_eq!(fs::read(&path).unwrap(), before, "left untouched");
        fs::remove_dir_all(&dir).unwrap();
    }

    // a directory from before segments: its data.wal is replayed first and
    // deleted once a flush commits
    #[test]
    fn legacy_wal_is_replayed_then_retired_by_a_flush() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let legacy = dir.join(LEGACY_WAL);
        let mut wal = Wal::open(legacy.to_str().unwrap()).unwrap();
        wal.put("a", "legacy").unwrap();
        wal.put("b", "legacy").unwrap();
        drop(wal);

        let mut db = open(&dir);
        assert_eq!(db.get("a").unwrap(), Some("legacy".into()));
        db.put("b", "segment").unwrap(); // newer than the legacy log
        drop(db);
        let mut db = open(&dir);
        assert_eq!(db.get("b").unwrap(), Some("segment".into()));
        db.flush().unwrap();
        assert!(!legacy.exists());
        drop(db);
        let db = open(&dir);
        assert_eq!(db.get("a").unwrap(), Some("legacy".into()));
        assert_eq!(db.get("b").unwrap(), Some("segment".into()));
        fs::remove_dir_all(&dir).unwrap();
    }

    // ---- QA #9 adversarial ----

    fn qa_snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let p = e.unwrap().path();
                let b = fs::read(&p).unwrap();
                (p, b)
            })
            .collect()
    }

    fn restore(dir: &Path, snap: &[(PathBuf, Vec<u8>)]) {
        fs::remove_dir_all(dir).unwrap();
        fs::create_dir_all(dir).unwrap();
        for (p, b) in snap {
            fs::write(p, b).unwrap();
        }
    }

    // (a) crash right after rotation: the new segment holds only a 5-byte
    // prefix of its header, the data sits in the previous segment. Open must
    // succeed with everything, and so must the open after that (when the
    // reset segment is no longer the newest).
    #[test]
    fn qa_torn_header_in_freshly_rotated_segment() {
        let dir = temp_dir();
        let mut db = open(&dir);
        for i in 0..300 {
            db.put(&format!("k{i}"), &format!("v{i}")).unwrap();
        }
        drop(db);
        let last = *segments_on_disk(&dir).last().unwrap();
        let hdr = crate::record::header(crate::record::WAL_MAGIC, 7);
        fs::write(dir.join(segment_name(last + 1)), &hdr[..5]).unwrap();

        let mut db = LsmTree::open(dir.to_str().unwrap()).expect("open after torn header");
        for i in 0..300 {
            assert_eq!(db.get(&format!("k{i}")).unwrap(), Some(format!("v{i}")));
        }
        db.put("after", "1").unwrap();
        drop(db);
        let db = LsmTree::open(dir.to_str().unwrap()).expect("second open after torn header");
        for i in 0..300 {
            assert_eq!(db.get(&format!("k{i}")).unwrap(), Some(format!("v{i}")));
        }
        assert_eq!(db.get("after").unwrap(), Some("1".into()));
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }

    // (b) byte flips in a NON-newest segment: open must error, or replay
    // exactly the original data. Never succeed with a record missing.
    #[test]
    fn qa_byte_flip_in_older_segment_never_silently_drops() {
        let dir = temp_dir();
        let mut db = open(&dir);
        let n = 400;
        for i in 0..n {
            db.put(&format!("k{i:04}"), &format!("value-{i}")).unwrap();
        }
        drop(db);
        let segs = segments_on_disk(&dir);
        assert!(segs.len() >= 3, "{segs:?}");
        let snap = qa_snapshot(&dir);
        let target = dir.join(segment_name(segs[0]));
        let clean = fs::read(&target).unwrap();
        let (mut errs, mut oks) = (0, 0);
        for at in 0..clean.len() {
            for mask in [0x01u8, 0xFF] {
                restore(&dir, &snap);
                let mut bad = clean.clone();
                bad[at] ^= mask;
                fs::write(&target, &bad).unwrap();
                match LsmTree::open(dir.to_str().unwrap()) {
                    Err(_) => {
                        errs += 1;
                        assert_eq!(
                            fs::read(&target).unwrap(),
                            bad,
                            "byte {at}: modified on error"
                        );
                    }
                    Ok(db) => {
                        oks += 1;
                        for i in 0..n {
                            assert_eq!(
                                db.get(&format!("k{i:04}")).unwrap(),
                                Some(format!("value-{i}")),
                                "byte {at} mask {mask:#x}: record {i} silently lost/changed"
                            );
                        }
                    }
                }
            }
        }
        eprintln!("qa flip older segment: {errs} errors, {oks} benign");
        fs::remove_dir_all(&dir).unwrap();
    }

    // (c) 30 open/write/close cycles with no flush
    #[test]
    fn qa_thirty_reopen_cycles_without_flush() {
        let dir = temp_dir();
        for c in 0..30 {
            let mut db = open(&dir);
            for k in 0..=c {
                assert_eq!(
                    db.get(&format!("c{k}")).unwrap().is_some(),
                    k < c,
                    "cycle {c} key {k}"
                );
            }
            db.put(&format!("c{c}"), &format!("v{c}")).unwrap();
            db.put("shared", &format!("v{c}")).unwrap();
        }
        let db = open(&dir);
        for c in 0..30 {
            assert_eq!(db.get(&format!("c{c}")).unwrap(), Some(format!("v{c}")));
        }
        assert_eq!(db.get("shared").unwrap(), Some("v29".into()));
        let segs = segments_on_disk(&dir);
        // reopening appends to the newest segment instead of starting one
        assert!(
            segs.len() <= 2,
            "segments piled up across reopens: {segs:?}"
        );
        drop(db);
        fs::remove_dir_all(&dir).unwrap();
    }
}
