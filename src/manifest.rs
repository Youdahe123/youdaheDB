//! MANIFEST (#8): the durable record of which SSTables are live.
//!
//! An append-only log of version edits. Appending an edit is what commits a
//! flush or a compaction: a table on disk that no edit adds is garbage, and
//! startup deletes it. Startup builds the live set from here, never from a
//! directory listing.
//!
//! Same container as the WAL (a 16-byte header with its own magic, then salted
//! records), but deliberately a separate type: the WAL may reset itself to empty
//! after a crash, and an empty manifest would mean "no live tables", which
//! would delete the whole database. A manifest is only ever created whole, by
//! writing a temp file and renaming it into place, and an empty or damaged one
//! refuses to open.

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::env::{EnvFile, EnvRef};
use crate::log::log_warn;
use crate::record::{self, HEADER_LEN};

pub const MANIFEST_NAME: &str = "MANIFEST";
const TMP_NAME: &str = "MANIFEST.tmp";
pub const MANIFEST_MAGIC: [u8; 8] = *b"YDBMAN01";
/// What a restore writes in place of the manifest until it is done (#48), so
/// a database restored halfway refuses to open. Shorter than a manifest's
/// header, so versions from before this refuse it too.
pub const RESTORING: &[u8] = b"restoring\n";
const EDIT_KEY: &str = "edit";
/// Past this many edits the manifest is rewritten as one snapshot.
const MAX_EDITS: usize = 1000;

/// Deepest level (#10). L0 holds flush outputs, which may overlap; L1..L3 hold
/// non-overlapping runs.
pub const MAX_LEVEL: u8 = 3;

/// One atomic change to the live set, written as text inside a checksummed
/// record: `add 7,9@1;del 3,4,5;next 10;log 4`. `next` is always present.
/// An added id carries its level as `id@level`; a bare id is L0, so manifests
/// written before levels existed (#10) read the same. `log`, when present, is
/// the oldest WAL segment still needed: everything in older segments is now in
/// a table (#9). `rsv lo-hi` reserves ids `lo..hi` for a compaction's outputs
/// before they are written, so a crash leaves them as garbage (ids below
/// `next`, unlisted) rather than tables startup would adopt as flush output.
/// An id in both `del` and `add` moves that table to a new level unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Edit {
    pub add: Vec<(u64, u8)>,
    pub del: Vec<u64>,
    pub next: u64,
    pub log: Option<u64>,
    pub rsv: Option<(u64, u64)>,
}

impl Edit {
    fn encode(&self) -> String {
        let list = |ids: &[u64]| ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        let mut parts = Vec::new();
        if !self.add.is_empty() {
            let adds = self
                .add
                .iter()
                .map(|&(id, level)| match level {
                    0 => id.to_string(),
                    l => format!("{id}@{l}"),
                })
                .collect::<Vec<_>>()
                .join(",");
            parts.push(format!("add {adds}"));
        }
        if !self.del.is_empty() {
            parts.push(format!("del {}", list(&self.del)));
        }
        parts.push(format!("next {}", self.next));
        if let Some(log) = self.log {
            parts.push(format!("log {log}"));
        }
        if let Some((lo, hi)) = self.rsv {
            parts.push(format!("rsv {lo}-{hi}"));
        }
        parts.join(";")
    }

    // strict: an unknown verb, a repeated verb or a bad number is an error,
    // never skipped, since skipping would silently change the live set
    fn parse(text: &str) -> Result<Edit, String> {
        let mut edit = Edit::default();
        let mut seen = Vec::new();
        let mut next = None;
        for part in text.split(';') {
            let (verb, args) = part
                .split_once(' ')
                .ok_or_else(|| format!("malformed edit part {part:?}"))?;
            if seen.contains(&verb) {
                return Err(format!("repeated verb {verb:?}"));
            }
            seen.push(verb);
            let num = |s: &str| s.parse::<u64>().map_err(|_| format!("bad number {s:?}"));
            match verb {
                "add" => {
                    edit.add = args
                        .split(',')
                        .map(|a| match a.split_once('@') {
                            None => Ok((num(a)?, 0)),
                            Some((id, level)) => {
                                let level = level
                                    .parse::<u8>()
                                    .ok()
                                    .filter(|l| (1..=MAX_LEVEL).contains(l))
                                    .ok_or_else(|| format!("bad level {level:?}"))?;
                                Ok((num(id)?, level))
                            }
                        })
                        .collect::<Result<_, String>>()?
                }
                "del" => edit.del = args.split(',').map(num).collect::<Result<_, _>>()?,
                "next" => next = Some(num(args)?),
                "log" => edit.log = Some(num(args)?),
                "rsv" => {
                    let (lo, hi) = args
                        .split_once('-')
                        .ok_or_else(|| format!("bad reservation {args:?}"))?;
                    let (lo, hi) = (num(lo)?, num(hi)?);
                    if lo > hi {
                        return Err(format!("bad reservation {args:?}"));
                    }
                    edit.rsv = Some((lo, hi));
                }
                _ => return Err(format!("unknown verb {verb:?}")),
            }
        }
        edit.next = next.ok_or("edit without next")?;
        Ok(edit)
    }
}

/// The live set the edits add up to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Version {
    /// live table id -> level
    pub live: BTreeMap<u64, u8>,
    pub next: u64,
    /// oldest WAL segment still needed
    pub log: u64,
    /// ids `lo..hi` handed to a compaction that hasn't committed yet
    pub reserved: Option<(u64, u64)>,
}

impl Version {
    fn apply(&self, edit: &Edit) -> Result<Version, String> {
        let mut v = self.clone();
        for id in &edit.del {
            if v.live.remove(id).is_none() {
                return Err(format!("edit deletes table {id}, which is not live"));
            }
        }
        // ids are never reused: a new table is either past the old next (a
        // flush) or inside the open reservation (a compaction's output, whose
        // ids were set aside before it was written)
        let mut used_reservation = false;
        for &(id, level) in &edit.add {
            let fresh = id >= self.next && id < edit.next;
            let reserved = self.reserved.is_some_and(|(lo, hi)| id >= lo && id < hi);
            // deleted and re-added in one edit: the same file moving to a
            // deeper level untouched (a trivial move), not a reused id
            let moved =
                edit.del.contains(&id) && self.live.get(&id).is_some_and(|&old| level > old);
            if level > MAX_LEVEL
                || !(fresh || reserved || moved)
                || v.live.insert(id, level).is_some()
            {
                return Err(format!(
                    "edit adds table {id}@{level}: reused, live or not reserved"
                ));
            }
            used_reservation |= reserved;
        }
        // a compaction's commit closes its reservation, even one that wrote
        // nothing (every entry was a dropped tombstone)
        if used_reservation || (edit.rsv.is_none() && !edit.del.is_empty()) {
            v.reserved = None;
        }
        if let Some((lo, hi)) = edit.rsv {
            // a reservation can only cover ids never handed out: from the old
            // next (or later) up to the new next. A snapshot replays onto an
            // empty version, where that holds trivially.
            if lo < self.next || hi > edit.next || lo > hi {
                return Err(format!("bad reservation {lo}-{hi} (next {})", self.next));
            }
            v.reserved = Some((lo, hi));
        }
        if edit.next < v.next {
            return Err(format!("next went backwards: {} -> {}", v.next, edit.next));
        }
        v.next = edit.next;
        if let Some(log) = edit.log {
            if log < v.log {
                return Err(format!("log went backwards: {} -> {log}", v.log));
            }
            v.log = log;
        }
        Ok(v)
    }

    /// Live tables as (id, level), newest id first.
    pub fn tables(&self) -> Vec<(u64, u8)> {
        self.live
            .iter()
            .rev()
            .map(|(&id, &level)| (id, level))
            .collect()
    }

    fn snapshot(&self) -> Edit {
        Edit {
            add: self.live.iter().map(|(&id, &level)| (id, level)).collect(),
            del: vec![],
            next: self.next,
            log: Some(self.log),
            // an open reservation must survive a rewrite between reserve and
            // commit, or the commit would be refused after the next reopen
            rsv: self.reserved,
        }
    }
}

pub struct Manifest {
    env: EnvRef,
    dir: PathBuf,
    // None once a write has failed: a partial record may be on disk, and any
    // edit appended after it would be unreadable, so the handle refuses
    // everything until the database is reopened
    file: Option<Box<dyn EnvFile>>,
    salt: u32,
    edits: usize,
    version: Version,
    // where a torn last edit starts. Cut off only by repair_tail(), once the
    // caller has checked everything else, so a failed open writes nothing
    torn_at: Option<u64>,
}

fn bad(path: &Path, why: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("corrupt {}: {why}", path.display()),
    )
}

impl Manifest {
    /// Opens the manifest in `dir`, or returns `None` if there isn't one.
    pub fn open(env: &EnvRef, dir: &Path) -> io::Result<Option<Manifest>> {
        let path = dir.join(MANIFEST_NAME);
        let mut file = match env.open_rw(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let len = file.len()?;
        let mut header = [0u8; HEADER_LEN as usize];
        if len < HEADER_LEN {
            let mut text = Vec::new();
            file.read_to_end(&mut text)?;
            if text == RESTORING {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} is a restore that never finished: delete it and restore again",
                        dir.display()
                    ),
                ));
            }
            return Err(bad(&path, "shorter than its header"));
        }
        file.read_exact(&mut header)?;
        let salt = record::parse_header(&path, &header, MANIFEST_MAGIC)?;

        let (records, torn_at) = record::read_log(&**env, &mut file, &path, salt, HEADER_LEN, len)?;
        if records.is_empty() {
            // created whole with a snapshot, so this is damage, not a new db
            return Err(bad(&path, "no edits"));
        }
        let mut version = Version::default();
        for (key, value) in &records {
            let text = match (key.as_str(), value) {
                (EDIT_KEY, Some(text)) => text,
                _ => return Err(bad(&path, format!("unexpected record {key:?}"))),
            };
            let edit = Edit::parse(text).map_err(|e| bad(&path, e))?;
            version = version.apply(&edit).map_err(|e| bad(&path, e))?;
        }

        Ok(Some(Manifest {
            env: env.clone(),
            dir: dir.to_path_buf(),
            file: Some(env.open_append(&path)?),
            salt,
            edits: records.len(),
            version,
            torn_at,
        }))
    }

    /// Creates a manifest holding `version`, replacing any existing one.
    pub fn create(env: &EnvRef, dir: &Path, version: Version) -> io::Result<Manifest> {
        let mut manifest = Manifest {
            env: env.clone(),
            dir: dir.to_path_buf(),
            file: None,
            salt: 0,
            edits: 0,
            version,
            torn_at: None,
        };
        manifest.rewrite()?;
        Ok(manifest)
    }

    /// Whether a write failed: a record may be partly or wholly on disk, and
    /// every later append is refused until reopen.
    pub fn is_poisoned(&self) -> bool {
        self.file.is_none()
    }

    pub fn version(&self) -> &Version {
        &self.version
    }

    /// Whether the last edit was torn. Usually a crash mid-append, but bit rot
    /// in a committed edit looks the same, so the caller must not treat tables
    /// that edit may have added as garbage.
    #[cfg(test)]
    pub fn had_torn_tail(&self) -> bool {
        self.torn_at.is_some()
    }

    /// Cuts off a torn last edit. Until then appends are refused, since they
    /// would land behind the garbage.
    pub fn repair_tail(&mut self) -> io::Result<()> {
        if let Some(pos) = self.torn_at {
            let file = self.env.open_rw(&self.dir.join(MANIFEST_NAME))?;
            file.set_len(pos)?;
            file.sync_all()?;
            self.torn_at = None;
        }
        Ok(())
    }

    /// Rewrites the manifest as one snapshot if it holds more than one edit.
    /// Called once the rest of startup has succeeded, so a failed open never
    /// changes the directory.
    pub fn compact_log(&mut self) -> io::Result<()> {
        if self.edits > 1 {
            self.rewrite()?;
        }
        Ok(())
    }

    /// Durably appends `edit`. Returning Ok is the commit point.
    pub fn append(&mut self, edit: &Edit) -> io::Result<()> {
        let path = self.dir.join(MANIFEST_NAME);
        let next = self.version.apply(edit).map_err(|e| {
            io::Error::new(io::ErrorKind::InvalidInput, format!("invalid edit: {e}"))
        })?;
        if self.torn_at.is_some() {
            return Err(io::Error::other(
                "manifest has a torn tail; repair it first",
            ));
        }
        let file = self.file.as_mut().ok_or_else(|| {
            io::Error::other("manifest write failed earlier; reopen the database")
        })?;
        let mut rec = Vec::new();
        record::encode(&mut rec, self.salt, EDIT_KEY, Some(&edit.encode()));
        if let Err(e) = file.write_all(&rec).and_then(|_| file.sync_all()) {
            self.file = None;
            return Err(io::Error::new(e.kind(), format!("{}: {e}", path.display())));
        }
        self.version = next;
        self.edits += 1;
        if self.edits > MAX_EDITS {
            // the edit is already committed; a failed rewrite only leaves the
            // longer manifest in place (or poisons the handle, see rewrite)
            if let Err(e) = self.rewrite() {
                log_warn!(
                    self.env,
                    "manifest: rewrite failed, keeping the old one: {e}"
                );
            }
        }
        Ok(())
    }

    // Writes the whole live set as one edit to a temp file, fsyncs it, renames
    // it over MANIFEST and fsyncs the directory. Until the rename, the old
    // manifest is untouched; after it, the handle is reopened so later edits go
    // to the new file rather than the unlinked old inode.
    fn rewrite(&mut self) -> io::Result<()> {
        let path = self.dir.join(MANIFEST_NAME);
        let tmp = self.dir.join(TMP_NAME);
        let salt = record::new_salt(&*self.env);
        let mut bytes = record::header(MANIFEST_MAGIC, salt).to_vec();
        record::encode(
            &mut bytes,
            salt,
            EDIT_KEY,
            Some(&self.version.snapshot().encode()),
        );
        let written = self.env.create_truncate(&tmp).and_then(|mut f| {
            f.write_all(&bytes)?;
            f.sync_all()
        });
        if let Err(e) = written {
            let _ = self.env.remove_file(&tmp);
            return Err(e);
        }
        self.env.rename(&tmp, &path)?;
        self.file = None;
        self.env.sync_dir(&path)?;
        self.file = Some(self.env.open_append(&path)?);
        self.salt = salt;
        self.edits = 1;
        Ok(())
    }
}

/// Deletes a leftover temp manifest from a rewrite that crashed before its
/// rename. The real MANIFEST was never touched, so the temp file is garbage.
pub fn remove_tmp(env: &EnvRef, dir: &Path) -> io::Result<bool> {
    match env.remove_file(&dir.join(TMP_NAME)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use std::fs::{self, File, OpenOptions};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_dir() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "youdahedb-manifest-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn version(live: &[u64], next: u64) -> Version {
        Version {
            live: live.iter().map(|&id| (id, 0)).collect(),
            next,
            log: 0,
            reserved: None,
        }
    }

    #[test]
    fn edits_round_trip_through_text() {
        let e = Edit {
            add: vec![(7, 0)],
            del: vec![3, 4, 5],
            next: 8,
            log: None,
            rsv: None,
        };
        assert_eq!(e.encode(), "add 7;del 3,4,5;next 8");
        assert_eq!(Edit::parse(&e.encode()).unwrap(), e);
        let with_log = Edit {
            log: Some(4),
            ..e.clone()
        };
        assert_eq!(with_log.encode(), "add 7;del 3,4,5;next 8;log 4");
        assert_eq!(Edit::parse(&with_log.encode()).unwrap(), with_log);
        let only_next = Edit {
            next: 2,
            ..Edit::default()
        };
        assert_eq!(Edit::parse(&only_next.encode()).unwrap(), only_next);
    }

    #[test]
    fn levels_and_reservations_round_trip() {
        let e = Edit {
            add: vec![(7, 0), (9, 2)],
            del: vec![3],
            next: 12,
            log: None,
            rsv: Some((10, 12)),
        };
        assert_eq!(e.encode(), "add 7,9@2;del 3;next 12;rsv 10-12");
        assert_eq!(Edit::parse(&e.encode()).unwrap(), e);
        // a manifest from before levels: bare ids are L0
        assert_eq!(
            Edit::parse("add 4,5;next 6").unwrap().add,
            vec![(4, 0), (5, 0)]
        );
        for bad in [
            "add 1@4;next 2",
            "add 1@0;next 2",
            "add 1@x;next 2",
            "next 5;rsv 4-3",
            "next 5;rsv 4",
        ] {
            assert!(Edit::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn reserved_ids_can_be_added_once_and_only_while_reserved() {
        let v = version(&[1], 2);
        let r = v
            .apply(&Edit {
                next: 5,
                rsv: Some((2, 5)),
                ..Edit::default()
            })
            .unwrap();
        assert_eq!(r.reserved, Some((2, 5)));
        // below next, unreserved: refused
        assert!(version(&[1], 5)
            .apply(&Edit {
                add: vec![(3, 1)],
                next: 5,
                ..Edit::default()
            })
            .is_err());
        let done = r
            .apply(&Edit {
                add: vec![(2, 1), (3, 1)],
                del: vec![1],
                next: 5,
                ..Edit::default()
            })
            .unwrap();
        assert_eq!(done.reserved, None);
        assert_eq!(done.live, [(2, 1), (3, 1)].into_iter().collect());
        // the commit closed the reservation: id 4 can't be added later
        assert!(done
            .apply(&Edit {
                add: vec![(4, 1)],
                next: 5,
                ..Edit::default()
            })
            .is_err());
        // a reservation can't reach back below next
        assert!(v
            .apply(&Edit {
                next: 5,
                rsv: Some((1, 5)),
                ..Edit::default()
            })
            .is_err());
    }

    #[test]
    fn a_table_can_move_levels_in_one_edit_but_not_come_back_later() {
        let v = version(&[1, 2], 3);
        let moved = v
            .apply(&Edit {
                add: vec![(1, 2)],
                del: vec![1],
                next: 3,
                ..Edit::default()
            })
            .unwrap();
        assert_eq!(moved.live, [(1, 2), (2, 0)].into_iter().collect());
        let gone = moved
            .apply(&Edit {
                del: vec![1],
                next: 3,
                ..Edit::default()
            })
            .unwrap();
        assert!(gone
            .apply(&Edit {
                add: vec![(1, 1)],
                next: 3,
                ..Edit::default()
            })
            .is_err());
    }

    #[test]
    fn an_open_reservation_survives_a_manifest_rewrite() {
        let dir = temp_dir();
        let mut m = Manifest::create(&crate::env::std_env(), &dir, version(&[1], 2)).unwrap();
        m.append(&Edit {
            next: 4,
            rsv: Some((2, 4)),
            ..Edit::default()
        })
        .unwrap();
        m.rewrite().unwrap();
        drop(m);
        let mut m = Manifest::open(&crate::env::std_env(), &dir)
            .unwrap()
            .unwrap();
        assert_eq!(m.version().reserved, Some((2, 4)));
        m.append(&Edit {
            add: vec![(2, 1)],
            del: vec![1],
            next: 4,
            ..Edit::default()
        })
        .unwrap();
        assert_eq!(m.version().live, [(2, 1)].into_iter().collect());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parser_rejects_anything_it_does_not_understand() {
        for text in [
            "add 1;next 2;lsn 0",
            "add x;next 2",
            "add 1",
            "next 2;next 3",
            "add 1;;next 2",
            "",
        ] {
            assert!(Edit::parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn version_rejects_impossible_edits() {
        let v = version(&[1, 2], 3);
        assert!(v
            .apply(&Edit {
                del: vec![9],
                next: 3,
                ..Edit::default()
            })
            .is_err());
        assert!(v
            .apply(&Edit {
                add: vec![(2, 0)],
                next: 3,
                ..Edit::default()
            })
            .is_err());
        assert!(v
            .apply(&Edit {
                add: vec![(3, 0)],
                next: 3,
                ..Edit::default()
            })
            .is_err());
        assert!(v
            .apply(&Edit {
                next: 1,
                ..Edit::default()
            })
            .is_err());
        let ok = v
            .apply(&Edit {
                add: vec![(3, 0)],
                del: vec![1, 2],
                next: 4,
                log: None,
                rsv: None,
            })
            .unwrap();
        assert_eq!(ok, version(&[3], 4));
        // a deleted id can't come back
        let gone = v
            .apply(&Edit {
                add: vec![],
                del: vec![1],
                next: 3,
                log: None,
                rsv: None,
            })
            .unwrap();
        assert!(gone
            .apply(&Edit {
                add: vec![(1, 0)],
                del: vec![],
                next: 3,
                log: None,
                rsv: None,
            })
            .is_err());
    }

    #[test]
    fn appended_edits_survive_a_reopen_and_get_compacted_to_a_snapshot() {
        let dir = temp_dir();
        let mut m = Manifest::create(&crate::env::std_env(), &dir, Version::default()).unwrap();
        m.append(&Edit {
            add: vec![(0, 0)],
            next: 1,
            ..Edit::default()
        })
        .unwrap();
        m.append(&Edit {
            add: vec![(1, 0)],
            next: 2,
            ..Edit::default()
        })
        .unwrap();
        m.append(&Edit {
            add: vec![(2, 0)],
            del: vec![0, 1],
            next: 3,
            log: None,
            rsv: None,
        })
        .unwrap();
        drop(m);

        let mut m = Manifest::open(&crate::env::std_env(), &dir)
            .unwrap()
            .unwrap();
        assert_eq!(m.version(), &version(&[2], 3));
        m.compact_log().unwrap();
        assert_eq!(m.edits, 1, "rewritten as one snapshot");
        drop(m);
        // and an append after that rewrite lands in the new file
        let mut m = Manifest::open(&crate::env::std_env(), &dir)
            .unwrap()
            .unwrap();
        m.append(&Edit {
            add: vec![(3, 0)],
            next: 4,
            ..Edit::default()
        })
        .unwrap();
        drop(m);
        assert_eq!(
            Manifest::open(&crate::env::std_env(), &dir)
                .unwrap()
                .unwrap()
                .version(),
            &version(&[2, 3], 4)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_manifest_is_none() {
        let dir = temp_dir();
        assert!(Manifest::open(&crate::env::std_env(), &dir)
            .unwrap()
            .is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    // an empty, short, zeroed or header-only manifest must never read as an
    // empty live set
    #[test]
    fn empty_or_damaged_manifest_refuses_to_open() {
        let dir = temp_dir();
        let path = dir.join(MANIFEST_NAME);
        let header = record::header(MANIFEST_MAGIC, 5);
        for bytes in [vec![], header[..7].to_vec(), vec![0u8; 16], header.to_vec()] {
            fs::write(&path, &bytes).unwrap();
            assert!(
                Manifest::open(&crate::env::std_env(), &dir).is_err(),
                "{bytes:?}"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes, "file must be left alone");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unknown_verb_on_disk_refuses_to_open() {
        let dir = temp_dir();
        let mut bytes = record::header(MANIFEST_MAGIC, 5).to_vec();
        record::encode(&mut bytes, 5, EDIT_KEY, Some("add 1;next 2;lsn 0"));
        fs::write(dir.join(MANIFEST_NAME), &bytes).unwrap();
        assert!(Manifest::open(&crate::env::std_env(), &dir).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    // a crash mid-append leaves a torn last edit: it was never committed
    #[test]
    fn torn_last_edit_is_dropped() {
        let dir = temp_dir();
        let mut m = Manifest::create(&crate::env::std_env(), &dir, version(&[0], 1)).unwrap();
        m.append(&Edit {
            add: vec![(1, 0)],
            next: 2,
            ..Edit::default()
        })
        .unwrap();
        drop(m);
        let path = dir.join(MANIFEST_NAME);
        let len = fs::metadata(&path).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(len - 2)
            .unwrap();
        let before = fs::read(&path).unwrap();
        let mut m = Manifest::open(&crate::env::std_env(), &dir)
            .unwrap()
            .unwrap();
        assert_eq!(m.version(), &version(&[0], 1));
        assert!(m.had_torn_tail());
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "open alone writes nothing"
        );
        let edit = Edit {
            add: vec![(1, 0)],
            del: vec![],
            next: 2,
            log: None,
            rsv: None,
        };
        assert!(m.append(&edit).is_err(), "no appends behind garbage");
        m.repair_tail().unwrap();
        m.append(&edit).unwrap();
        drop(m);
        let reopened = Manifest::open(&crate::env::std_env(), &dir)
            .unwrap()
            .unwrap();
        assert_eq!(reopened.version(), &version(&[0, 1], 2));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_write_poisons_the_handle() {
        let dir = temp_dir();
        let mut m = Manifest::create(&crate::env::std_env(), &dir, Version::default()).unwrap();
        // swap in a read-only handle so the next write fails
        m.file = Some(
            crate::env::std_env()
                .open_read(&dir.join(MANIFEST_NAME))
                .unwrap(),
        );
        assert!(m
            .append(&Edit {
                add: vec![(0, 0)],
                next: 1,
                ..Edit::default()
            })
            .is_err());
        let err = m
            .append(&Edit {
                add: vec![(0, 0)],
                next: 1,
                ..Edit::default()
            })
            .unwrap_err();
        assert!(err.to_string().contains("reopen"), "{err}");
        assert_eq!(m.version(), &Version::default(), "failed edit not applied");
        assert!(m.is_poisoned());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn runtime_rewrite_keeps_appending_to_the_new_file() {
        let dir = temp_dir();
        let mut m = Manifest::create(&crate::env::std_env(), &dir, Version::default()).unwrap();
        for i in 0..(MAX_EDITS as u64 + 5) {
            m.append(&Edit {
                add: vec![(i, 0)],
                next: i + 1,
                ..Edit::default()
            })
            .unwrap();
        }
        assert!(m.edits < 10, "rewritten during uptime, {} edits", m.edits);
        drop(m);
        let v = Manifest::open(&crate::env::std_env(), &dir)
            .unwrap()
            .unwrap()
            .version()
            .clone();
        assert_eq!(v.live.len(), MAX_EDITS + 5);
        assert_eq!(v.next, MAX_EDITS as u64 + 5);
        fs::remove_dir_all(&dir).unwrap();
    }

    // QA #10: a compaction commit that adds nothing (every entry was a dropped
    // tombstone) still ends the compaction, so it must close the reservation
    #[test]
    fn qa_lvl_commit_with_empty_add_closes_reservation() {
        let v = version(&[1, 2], 3);
        let v = v
            .apply(&Edit {
                next: 5,
                rsv: Some((3, 5)),
                ..Edit::default()
            })
            .unwrap();
        let v = v
            .apply(&Edit {
                del: vec![1, 2],
                next: 5,
                ..Edit::default()
            })
            .unwrap();
        assert!(v.live.is_empty());
        assert_eq!(v.reserved, None, "reservation outlived its compaction");
    }

    // QA #10: a stale reservation (crashed compaction) stays open across later
    // flushes, so an id from it can be added long after its file was deleted
    // as garbage. Pins current behaviour; a new rsv replaces it.
    #[test]
    fn qa_lvl_stale_reservation_is_replaced_by_the_next_one() {
        let v = version(&[1], 2);
        let v = v
            .apply(&Edit {
                next: 4,
                rsv: Some((2, 4)),
                ..Edit::default()
            })
            .unwrap();
        // flush after reopen
        let v = v
            .apply(&Edit {
                add: vec![(4, 0)],
                next: 5,
                ..Edit::default()
            })
            .unwrap();
        assert_eq!(
            v.reserved,
            Some((2, 4)),
            "flush does not touch the reservation"
        );
        let v2 = v
            .apply(&Edit {
                next: 7,
                rsv: Some((5, 7)),
                ..Edit::default()
            })
            .unwrap();
        assert_eq!(v2.reserved, Some((5, 7)));
        assert!(v2
            .apply(&Edit {
                add: vec![(2, 1)],
                next: 7,
                ..Edit::default()
            })
            .is_err());
        assert!(v2
            .apply(&Edit {
                add: vec![(5, 1)],
                del: vec![1],
                next: 7,
                ..Edit::default()
            })
            .is_ok());
    }

    // QA #10: a "move" edit may only push a table deeper; moving an L1+
    // table back up to L0 would put it above newer L0 data by id order
    #[test]
    fn qa_lvl_move_up_to_l0_is_refused() {
        let v = version(&[], 0)
            .apply(&Edit {
                add: vec![(0, 2)],
                next: 1,
                ..Edit::default()
            })
            .unwrap();
        let up = v.apply(&Edit {
            add: vec![(0, 0)],
            del: vec![0],
            next: 1,
            ..Edit::default()
        });
        assert!(
            up.is_err(),
            "manifest accepted moving table 0 from L2 to L0"
        );
    }

    #[test]
    fn a_table_moved_to_the_level_it_is_on_is_refused() {
        let mut v = version(&[], 4);
        v.live.insert(3, 1);
        let to = |level| Edit {
            add: vec![(3, level)],
            del: vec![3],
            next: 4,
            ..Edit::default()
        };
        assert!(v.apply(&to(1)).is_err());
        assert_eq!(v.apply(&to(2)).unwrap().live[&3], 2);
    }

    #[test]
    fn using_a_reserved_id_closes_the_reservation_with_nothing_deleted() {
        let mut v = version(&[], 5);
        v.reserved = Some((3, 5));
        let v = v
            .apply(&Edit {
                add: vec![(3, 1)],
                next: 5,
                ..Edit::default()
            })
            .unwrap();
        assert_eq!(v.reserved, None);
    }

    #[test]
    fn a_reservation_must_fit_between_the_old_next_and_the_new() {
        let v = version(&[], 5);
        let rsv = |lo, hi| {
            v.apply(&Edit {
                next: 10,
                rsv: Some((lo, hi)),
                ..Edit::default()
            })
        };
        for (lo, hi) in [(5, 10), (7, 7)] {
            assert_eq!(rsv(lo, hi).unwrap().reserved, Some((lo, hi)));
        }
        for (lo, hi) in [(4, 10), (5, 11), (9, 7)] {
            assert!(rsv(lo, hi).is_err(), "{lo}-{hi}");
        }
        assert_eq!(Edit::parse("next 10;rsv 7-7").unwrap().rsv, Some((7, 7)));
        assert!(Edit::parse("next 10;rsv 8-7").is_err());
    }

    // only "no such file" means there is no manifest: taking another error
    // for that would start an empty database over a real one
    #[test]
    fn a_manifest_that_cannot_be_opened_is_an_error() {
        let env = crate::env::std_env();
        let dir = Path::new("bad\0dir");
        assert!(Manifest::open(&env, dir).is_err());
        assert!(remove_tmp(&env, dir).is_err());
    }

    #[test]
    fn a_manifest_cut_at_or_inside_its_header_says_which() {
        let dir = temp_dir();
        let path = dir.join(MANIFEST_NAME);
        let header = record::header(MANIFEST_MAGIC, 7);
        for (len, why) in [(15, "shorter than its header"), (16, "no edits")] {
            fs::write(&path, &header[..len]).unwrap();
            let err = Manifest::open(&crate::env::std_env(), &dir).err().unwrap();
            assert!(err.to_string().contains(why), "{len} bytes: {err}");
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_manifest_is_rewritten_only_past_the_edit_limit() {
        let dir = temp_dir();
        let path = dir.join(MANIFEST_NAME);
        let mut m = Manifest::create(&crate::env::std_env(), &dir, Version::default()).unwrap();
        let one_edit = fs::read(&path).unwrap();
        m.compact_log().unwrap();
        assert_eq!(fs::read(&path).unwrap(), one_edit, "already one snapshot");

        let add = |id| Edit {
            add: vec![(id, 0)],
            next: id + 1,
            ..Edit::default()
        };
        m.append(&add(0)).unwrap();
        assert_eq!(m.edits, 2);
        m.edits = MAX_EDITS - 1;
        m.append(&add(1)).unwrap();
        assert_eq!(m.edits, MAX_EDITS, "at the limit, not past it");
        m.append(&add(2)).unwrap();
        assert_eq!(m.edits, 1, "past it");
        fs::remove_dir_all(&dir).unwrap();
    }
}
