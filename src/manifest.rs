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

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::record::{self, HEADER_LEN};
use crate::sstable::sync_parent_dir;

pub const MANIFEST_NAME: &str = "MANIFEST";
const TMP_NAME: &str = "MANIFEST.tmp";
pub const MANIFEST_MAGIC: [u8; 8] = *b"YDBMAN01";
const EDIT_KEY: &str = "edit";
/// Past this many edits the manifest is rewritten as one snapshot.
const MAX_EDITS: usize = 1000;

/// One atomic change to the live set, written as text inside a checksummed
/// record: `add 7;del 3,4,5;next 8;log 4`. `next` is always present. `log`,
/// when present, is the oldest WAL segment still needed: everything in older
/// segments is now in a table (#9).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Edit {
    pub add: Vec<u64>,
    pub del: Vec<u64>,
    pub next: u64,
    pub log: Option<u64>,
}

impl Edit {
    fn encode(&self) -> String {
        let list = |ids: &[u64]| ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        let mut parts = Vec::new();
        if !self.add.is_empty() {
            parts.push(format!("add {}", list(&self.add)));
        }
        if !self.del.is_empty() {
            parts.push(format!("del {}", list(&self.del)));
        }
        parts.push(format!("next {}", self.next));
        if let Some(log) = self.log {
            parts.push(format!("log {log}"));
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
                "add" => edit.add = args.split(',').map(num).collect::<Result<_, _>>()?,
                "del" => edit.del = args.split(',').map(num).collect::<Result<_, _>>()?,
                "next" => next = Some(num(args)?),
                "log" => edit.log = Some(num(args)?),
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
    pub live: BTreeSet<u64>,
    pub next: u64,
    /// oldest WAL segment still needed
    pub log: u64,
}

impl Version {
    fn apply(&self, edit: &Edit) -> Result<Version, String> {
        let mut v = self.clone();
        for id in &edit.del {
            if !v.live.remove(id) {
                return Err(format!("edit deletes table {id}, which is not live"));
            }
        }
        // ids are never reused: a new table is always at or past the old next
        for &id in &edit.add {
            if id < self.next || id >= edit.next || !v.live.insert(id) {
                return Err(format!(
                    "edit adds table {id}: reused, live or not below next"
                ));
            }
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

    /// Live table ids, newest first.
    pub fn newest_first(&self) -> Vec<u64> {
        self.live.iter().rev().copied().collect()
    }

    fn snapshot(&self) -> Edit {
        Edit {
            add: self.live.iter().copied().collect(),
            del: vec![],
            next: self.next,
            log: Some(self.log),
        }
    }
}

pub struct Manifest {
    dir: PathBuf,
    // None once a write has failed: a partial record may be on disk, and any
    // edit appended after it would be unreadable, so the handle refuses
    // everything until the database is reopened
    file: Option<File>,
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
    pub fn open(dir: &Path) -> io::Result<Option<Manifest>> {
        let path = dir.join(MANIFEST_NAME);
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let len = file.metadata()?.len();
        let mut header = [0u8; HEADER_LEN as usize];
        if len < HEADER_LEN {
            return Err(bad(&path, "shorter than its header"));
        }
        (&file).read_exact(&mut header)?;
        let salt = record::parse_header(&path, &header, MANIFEST_MAGIC)?;

        let (records, torn_at) = record::read_log(&file, &path, salt, HEADER_LEN, len)?;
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
            dir: dir.to_path_buf(),
            file: Some(OpenOptions::new().append(true).open(&path)?),
            salt,
            edits: records.len(),
            version,
            torn_at,
        }))
    }

    /// Creates a manifest holding `version`, replacing any existing one.
    pub fn create(dir: &Path, version: Version) -> io::Result<Manifest> {
        let mut manifest = Manifest {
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
            let file = OpenOptions::new()
                .write(true)
                .open(self.dir.join(MANIFEST_NAME))?;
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
                eprintln!("manifest: rewrite failed, keeping the old one: {e}");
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
        let salt = record::new_salt();
        let mut bytes = record::header(MANIFEST_MAGIC, salt).to_vec();
        record::encode(
            &mut bytes,
            salt,
            EDIT_KEY,
            Some(&self.version.snapshot().encode()),
        );
        let written = File::create(&tmp).and_then(|mut f| {
            f.write_all(&bytes)?;
            f.sync_all()
        });
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        fs::rename(&tmp, &path)?;
        self.file = None;
        sync_parent_dir(&path)?;
        self.file = Some(OpenOptions::new().append(true).open(&path)?);
        self.salt = salt;
        self.edits = 1;
        Ok(())
    }
}

/// Deletes a leftover temp manifest from a rewrite that crashed before its
/// rename. The real MANIFEST was never touched, so the temp file is garbage.
pub fn remove_tmp(dir: &Path) -> io::Result<bool> {
    match fs::remove_file(dir.join(TMP_NAME)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            live: live.iter().copied().collect(),
            next,
            log: 0,
        }
    }

    #[test]
    fn edits_round_trip_through_text() {
        let e = Edit {
            add: vec![7],
            del: vec![3, 4, 5],
            next: 8,
            log: None,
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
                add: vec![2],
                next: 3,
                ..Edit::default()
            })
            .is_err());
        assert!(v
            .apply(&Edit {
                add: vec![3],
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
                add: vec![3],
                del: vec![1, 2],
                next: 4,
                log: None,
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
            })
            .unwrap();
        assert!(gone
            .apply(&Edit {
                add: vec![1],
                del: vec![],
                next: 3,
                log: None,
            })
            .is_err());
    }

    #[test]
    fn appended_edits_survive_a_reopen_and_get_compacted_to_a_snapshot() {
        let dir = temp_dir();
        let mut m = Manifest::create(&dir, Version::default()).unwrap();
        m.append(&Edit {
            add: vec![0],
            next: 1,
            ..Edit::default()
        })
        .unwrap();
        m.append(&Edit {
            add: vec![1],
            next: 2,
            ..Edit::default()
        })
        .unwrap();
        m.append(&Edit {
            add: vec![2],
            del: vec![0, 1],
            next: 3,
            log: None,
        })
        .unwrap();
        drop(m);

        let mut m = Manifest::open(&dir).unwrap().unwrap();
        assert_eq!(m.version(), &version(&[2], 3));
        m.compact_log().unwrap();
        assert_eq!(m.edits, 1, "rewritten as one snapshot");
        drop(m);
        // and an append after that rewrite lands in the new file
        let mut m = Manifest::open(&dir).unwrap().unwrap();
        m.append(&Edit {
            add: vec![3],
            next: 4,
            ..Edit::default()
        })
        .unwrap();
        drop(m);
        assert_eq!(
            Manifest::open(&dir).unwrap().unwrap().version(),
            &version(&[2, 3], 4)
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_manifest_is_none() {
        let dir = temp_dir();
        assert!(Manifest::open(&dir).unwrap().is_none());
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
            assert!(Manifest::open(&dir).is_err(), "{bytes:?}");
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
        assert!(Manifest::open(&dir).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    // a crash mid-append leaves a torn last edit: it was never committed
    #[test]
    fn torn_last_edit_is_dropped() {
        let dir = temp_dir();
        let mut m = Manifest::create(&dir, version(&[0], 1)).unwrap();
        m.append(&Edit {
            add: vec![1],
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
        let mut m = Manifest::open(&dir).unwrap().unwrap();
        assert_eq!(m.version(), &version(&[0], 1));
        assert!(m.had_torn_tail());
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "open alone writes nothing"
        );
        let edit = Edit {
            add: vec![1],
            del: vec![],
            next: 2,
            log: None,
        };
        assert!(m.append(&edit).is_err(), "no appends behind garbage");
        m.repair_tail().unwrap();
        m.append(&edit).unwrap();
        drop(m);
        let reopened = Manifest::open(&dir).unwrap().unwrap();
        assert_eq!(reopened.version(), &version(&[0, 1], 2));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn failed_write_poisons_the_handle() {
        let dir = temp_dir();
        let mut m = Manifest::create(&dir, Version::default()).unwrap();
        // swap in a read-only handle so the next write fails
        m.file = Some(File::open(dir.join(MANIFEST_NAME)).unwrap());
        assert!(m
            .append(&Edit {
                add: vec![0],
                next: 1,
                ..Edit::default()
            })
            .is_err());
        let err = m
            .append(&Edit {
                add: vec![0],
                next: 1,
                ..Edit::default()
            })
            .unwrap_err();
        assert!(err.to_string().contains("reopen"), "{err}");
        assert_eq!(m.version(), &Version::default(), "failed edit not applied");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn runtime_rewrite_keeps_appending_to_the_new_file() {
        let dir = temp_dir();
        let mut m = Manifest::create(&dir, Version::default()).unwrap();
        for i in 0..(MAX_EDITS as u64 + 5) {
            m.append(&Edit {
                add: vec![i],
                next: i + 1,
                ..Edit::default()
            })
            .unwrap();
        }
        assert!(m.edits < 10, "rewritten during uptime, {} edits", m.edits);
        drop(m);
        let v = Manifest::open(&dir).unwrap().unwrap().version().clone();
        assert_eq!(v.live.len(), MAX_EDITS + 5);
        assert_eq!(v.next, MAX_EDITS as u64 + 5);
        fs::remove_dir_all(&dir).unwrap();
    }
}
