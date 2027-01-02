use std::io::{self, Read, Write};
use std::path::Path;

use crate::env::{self, EnvFile, EnvRef};
use crate::record::{self, Corruption, Damage, HEADER_LEN, WAL_MAGIC, WAL_MAGIC_V1};
use crate::trace::{NoTrace, Step, Tracer};

// single operation in the log, None value means the key was deleted
pub struct WalEntry {
    pub key: String,
    pub value: Option<String>,
}

// append only log that writes every operation to disk before memory
pub struct Wal {
    // unbuffered: every record is one write_all then fsync, and after a
    // failure there must be no half-record left in a buffer to flush later
    file: Box<dyn EnvFile>,
    env: EnvRef,
    salt: u32,
    // file length when this handle opened it
    base: u64,
    // bytes this handle appended
    written: u64,
    // a v1 segment from before #18: replayed, never appended to (the engine
    // starts a fresh segment instead), so one file never mixes formats
    legacy: bool,
    // set when the file's contents can no longer be trusted (a failed fsync,
    // or a failed write that couldn't be cut back); every write then fails
    // until reopen, whose replay sorts the file out
    poisoned: bool,
}

impl Wal {
    pub fn open(env: &EnvRef, path: &str) -> io::Result<Self> {
        let file = env.open_append(Path::new(path))?;
        let base = file.len()?;
        let fresh = base == 0;
        let mut wal = Wal {
            file,
            env: env.clone(),
            salt: 0,
            base,
            written: 0,
            legacy: false,
            poisoned: false,
        };
        if fresh {
            // a new (or replay-reset) log starts with the format header. A
            // brand-new file is only durable once its directory entry is:
            // without this, power loss can drop the whole log after an ack
            wal.write_header()?;
            env.sync_dir(Path::new(path))?;
        } else {
            let mut header = [0u8; HEADER_LEN as usize];
            env.open_read(Path::new(path))?
                .read_exact(&mut header)
                .map_err(|_| unknown(path))?;
            let (magic, salt) =
                record::parse_header_any(Path::new(path), &header, &[WAL_MAGIC, WAL_MAGIC_V1])?;
            wal.salt = salt;
            wal.legacy = magic == WAL_MAGIC_V1;
        }
        Ok(wal)
    }

    // every header gets a fresh salt, so records from an older file can't
    // be mistaken for records of the new log
    fn write_header(&mut self) -> io::Result<()> {
        self.salt = record::new_salt(&*self.env);
        self.write_durably(&record::header(WAL_MAGIC, self.salt), &mut NoTrace)
    }

    #[cfg(test)]
    pub fn put(&mut self, key: &str, value: &str) -> io::Result<()> {
        self.append_batch(&[(key, Some(value))], &mut NoTrace)
    }

    #[cfg(test)]
    pub fn delete(&mut self, key: &str) -> io::Result<()> {
        self.append_batch(&[(key, None)], &mut NoTrace)
    }

    /// Appends every entry as one batch frame with one write_all and one
    /// fsync (#18): on return all of them are durable, and a crash before
    /// that leaves all or none of them on replay. None is a tombstone.
    pub(crate) fn append_batch<T: Tracer>(
        &mut self,
        entries: &[(&str, Option<&str>)],
        tracer: &mut T,
    ) -> io::Result<()> {
        if self.legacy {
            return Err(io::Error::other(
                "a v1 log segment is never appended to; rotate to a new one",
            ));
        }
        if entries.is_empty() {
            return Ok(());
        }
        let mut body_len = 0usize;
        for &(key, value) in entries {
            record::check_size(key, value)?;
            body_len += 8 + key.len() + value.map_or(0, str::len);
        }
        if body_len > record::MAX_BATCH_BODY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("batch max {} bytes", record::MAX_BATCH_BODY),
            ));
        }
        let mut frame = Vec::with_capacity(16 + body_len);
        record::encode_batch(&mut frame, self.salt, entries);
        self.write_durably(&frame, tracer)
    }

    /// True for a segment written before #18, which takes no appends.
    pub fn is_legacy(&self) -> bool {
        self.legacy
    }

    // A write that fails partway (ENOSPC, EIO) can leave a partial record.
    // Once the log rotates past it, that record would sit in an older segment,
    // where replay treats any torn tail as damage. So cut it back to the last
    // good byte; if even that fails, poison the handle.
    fn write_durably<T: Tracer>(&mut self, bytes: &[u8], tracer: &mut T) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::other(
                "the log failed an earlier write; reopen the database",
            ));
        }
        let good = self.len();
        let began = tracer.now();
        let wrote = self.file.write_all(bytes);
        tracer.step(began, || Step::WalWrite {
            bytes: bytes.len() as u64,
            ok: wrote.is_ok(),
        });
        if let Err(e) = wrote {
            if self
                .file
                .set_len(good)
                .and_then(|()| self.file.sync_all())
                .is_err()
            {
                self.poisoned = true;
            }
            return Err(e);
        }
        // after a failed fsync the kernel may have dropped the dirty pages and
        // a retry can falsely succeed (fsyncgate), so nothing in the file is
        // trusted again by this handle
        let began = tracer.now();
        let synced = self.sync();
        tracer.step(began, || Step::WalSync { ok: synced.is_ok() });
        if let Err(e) = synced {
            self.poisoned = true;
            return Err(e);
        }
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// Starts the log at `path`, which must not exist, to follow this one.
    /// Its name appears only once its header is durable.
    ///
    /// If the new file can't be written, this log still works. If it can't be
    /// put in place, the next open may or may not find it, and would take it
    /// for the newest. So nothing more may go into this one.
    pub fn next(&mut self, path: &str) -> io::Result<Wal> {
        let header = record::header(WAL_MAGIC, record::new_salt(&*self.env));
        env::write_tmp(&self.env, Path::new(path), &header)?;
        let next =
            env::install_tmp(&self.env, Path::new(path)).and_then(|()| Wal::open(&self.env, path));
        if next.is_err() {
            self.poisoned = true;
        }
        next
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    /// Current length of the file, which rotation is measured against.
    pub fn len(&self) -> u64 {
        self.base + self.written
    }

    // flush() only hands the bytes to the OS, which may hold them in its page
    // cache for seconds — that survives a process crash but NOT power loss.
    // sync_all() forces the disk to actually store them, which is the whole
    // point of a write ahead log. It is also the slowest line in the database.
    fn sync(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }

    // read the entire log from disk, used on startup to rebuild state after a crash.
    //
    // Every put is fsynced before it is acked, so a crash can only tear the
    // LAST record. That splits damage into two cases:
    // - nothing intact follows it: a torn tail. Cut it off, or new appends
    //   would land behind the garbage and be unreachable on the next replay.
    // - intact records follow it: real corruption with acked data behind it.
    //   Refuse to open and leave the file untouched, so nothing is lost.
    #[cfg(test)]
    pub fn replay(path: &str) -> io::Result<Vec<WalEntry>> {
        let env = crate::env::std_env();
        let (entries, good) = Self::read_segment(&env, path, true)?;
        if env.exists(Path::new(path)) {
            Self::replace_newest(&env, path, &good)?;
        }
        Ok(entries)
    }

    /// Reads one log file and changes nothing. Returns its entries and its
    /// good bytes: everything up to a torn tail.
    ///
    /// Only the newest segment can have been torn by a crash: in an older one
    /// a torn tail means data written after it, in later segments, sits
    /// behind damage, so it is an error.
    pub fn read_segment(
        env: &EnvRef,
        path: &str,
        newest: bool,
    ) -> io::Result<(Vec<WalEntry>, Vec<u8>)> {
        let file_path = Path::new(path);
        // Read once, and only ever used from memory: after a failed fsync a
        // second read could return different bytes (see `replace_newest`)
        let mut bytes = Vec::new();
        match env.open_read(file_path) {
            Ok(mut file) => file.read_to_end(&mut bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((vec![], vec![])),
            Err(e) => return Err(e),
        };
        let len = bytes.len() as u64;

        let header = &bytes[..len.min(HEADER_LEN) as usize];
        let magic_len = header.len().min(8);
        // all zeros: some filesystems (XFS) grow the file before the header's
        // fsync lands, so power loss there leaves zeros instead of a prefix
        let zeroed = len <= HEADER_LEN && header.iter().all(|&b| b == 0);
        let prefix_ok = |m: [u8; 8]| header[..magic_len] == m[..magic_len];
        if !prefix_ok(WAL_MAGIC) && !prefix_ok(WAL_MAGIC_V1) && !zeroed {
            return Err(unknown(path));
        }
        if len < HEADER_LEN || zeroed {
            // Crashed while writing the header itself. The header is fsynced
            // before any record goes in, so this file never held an acked
            // write, wherever it sits among the segments.
            return Ok((vec![], vec![]));
        }

        // a full header that fails its crc is corruption, never a torn tail
        let (magic, salt) =
            record::parse_header_any(file_path, header, &[WAL_MAGIC, WAL_MAGIC_V1])?;
        let unit: record::ReadUnit = if magic == WAL_MAGIC {
            record::read_batch
        } else {
            record::read_one
        };
        let (records, torn_at) = record::read_log_with(
            &**env,
            &mut io::Cursor::new(&bytes),
            file_path,
            salt,
            HEADER_LEN,
            len,
            unit,
        )?;
        if let Some(pos) = torn_at {
            if !newest {
                return Err(Corruption::error(file_path, pos, Damage::Truncated));
            }
            bytes.truncate(pos as usize);
        }
        let entries = records
            .into_iter()
            .map(|(key, value)| WalEntry { key, value })
            .collect();
        Ok((entries, bytes))
    }

    /// Replaces the newest log with a freshly written copy of `good`, the
    /// bytes [`Wal::read_segment`] returned for it (#211).
    ///
    /// The last process may have stopped on a failed fsync. The kernel can
    /// then mark the lost bytes clean: they still read back, and another fsync
    /// succeeds without storing them. Only writing them again does. It also
    /// cuts off a torn tail, which new appends would otherwise land behind.
    ///
    /// The older logs don't need it: a log whose fsync failed is poisoned, and
    /// a poisoned log is never rotated, so it is always the newest.
    ///
    /// The copy takes over the same name. Under the next one, a power loss
    /// could still tear the original, which would no longer be the newest log
    /// and so not allowed a torn tail.
    pub fn replace_newest(env: &EnvRef, path: &str, good: &[u8]) -> io::Result<()> {
        let fresh;
        let bytes = if good.is_empty() {
            fresh = record::header(WAL_MAGIC, record::new_salt(&**env));
            &fresh[..]
        } else {
            good
        };
        let path = Path::new(path);
        env::write_tmp(env, path, bytes).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "opening the database writes a copy of {}, which needs {} bytes free: {e}",
                    path.display(),
                    bytes.len()
                ),
            )
        })?;
        env::install_tmp(env, path)
    }

    /// Bytes this handle has appended to the log, headers included. Not the
    /// file length: a reopened segment already held bytes, see `len`.
    pub fn bytes_written(&self) -> u64 {
        self.written
    }
}

fn unknown(path: &str) -> io::Error {
    Corruption::error(Path::new(path), 0, Damage::UnknownFormat)
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use std::fs::{self, File, OpenOptions};

    #[test]
    fn test_put_and_replay() {
        let path = "test_wal_put.wal";

        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        wal.put("key1", "value1").unwrap();
        wal.put("key2", "value2").unwrap();
        drop(wal);

        let entries = Wal::replay(path).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, "key1");
        assert_eq!(entries[0].value, Some("value1".to_string()));
        assert_eq!(entries[1].key, "key2");
        assert_eq!(entries[1].value, Some("value2".to_string()));

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_open_creates_file() {
        let path = "test_wal_creates.wal";
        std::fs::remove_file(path).ok();

        assert!(Wal::open(&crate::env::std_env(), path).is_ok());
        assert!(std::path::Path::new(path).exists());

        std::fs::remove_file(path).unwrap();
    }

    // a fresh database has an empty log and must replay to an empty state
    // rather than erroring
    #[test]
    fn test_replay_empty_file() {
        let path = "test_wal_empty.wal";
        std::fs::remove_file(path).ok();

        Wal::open(&crate::env::std_env(), path).unwrap();
        assert_eq!(Wal::replay(path).unwrap().len(), 0);

        std::fs::remove_file(path).unwrap();
    }

    // replay must return every record in write order — that ordering is what
    // makes rebuilding the memtable produce the same final state
    #[test]
    fn test_replay_preserves_write_order() {
        let path = "test_wal_order.wal";
        std::fs::remove_file(path).ok();

        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        wal.put("a", "1").unwrap();
        wal.put("b", "2").unwrap();
        wal.put("a", "2").unwrap();
        wal.delete("b").unwrap();
        drop(wal);

        let entries = Wal::replay(path).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].key, "a");
        assert_eq!(entries[2].value, Some("2".to_string()));
        assert_eq!(entries[3].value, None);

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_delete_and_replay() {
        let path = "test_wal_del.wal";

        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        wal.put("key1", "value1").unwrap();
        wal.delete("key1").unwrap();
        drop(wal);

        let entries = Wal::replay(path).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].value, None);

        std::fs::remove_file(path).unwrap();
    }

    // a crash mid-append leaves half a record; replay must keep everything
    // before it, and the next append must be readable after reopening
    #[test]
    fn test_torn_tail_is_truncated_not_fatal() {
        let path = "test_wal_torn.wal";
        std::fs::remove_file(path).ok();

        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        wal.put("a", "1").unwrap();
        wal.put("b", "2").unwrap();
        drop(wal);
        let len = std::fs::metadata(path).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(len - 3)
            .unwrap();

        assert_eq!(Wal::replay(path).unwrap().len(), 1);
        Wal::open(&crate::env::std_env(), path)
            .unwrap()
            .put("c", "3")
            .unwrap();
        let entries = Wal::replay(path).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].key, "c");

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_flipped_byte_stops_replay_at_that_record() {
        let path = "test_wal_flip.wal";
        std::fs::remove_file(path).ok();

        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        wal.put("a", "1").unwrap();
        wal.put("b", "2").unwrap();
        drop(wal);
        let mut bytes = std::fs::read(path).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        std::fs::write(path, bytes).unwrap();

        let entries = Wal::replay(path).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "a");

        std::fs::remove_file(path).unwrap();
    }

    // acked records after a damaged one must never be cut off: replay refuses,
    // names the offset, and leaves the file exactly as it was
    #[test]
    fn test_corruption_mid_log_refuses_and_keeps_the_file() {
        let path = "test_wal_mid.wal";
        std::fs::remove_file(path).ok();

        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        wal.put("a", "1").unwrap();
        wal.put("b", "2").unwrap();
        wal.put("c", "3").unwrap();
        drop(wal);
        let mut bytes = std::fs::read(path).unwrap();
        let mut rec = Vec::new();
        record::encode_batch(&mut rec, 0, &[("a", Some("1"))]);
        let b_offset = HEADER_LEN as usize + rec.len();
        bytes[b_offset + rec.len() - 1] ^= 0xFF; // last byte of b's value
        std::fs::write(path, &bytes).unwrap();

        let err = Wal::replay(path).err().unwrap();
        let c = Corruption::of(&err).unwrap();
        assert_eq!(c.offset, b_offset as u64);
        assert_eq!(c.damage, Damage::Checksum);
        assert_eq!(std::fs::read(path).unwrap(), bytes);

        std::fs::remove_file(path).unwrap();
    }

    // a log from before the header existed must be refused, not wiped
    #[test]
    fn test_old_format_log_is_refused_untouched() {
        let path = "test_wal_old.wal";
        let mut old = Vec::new();
        old.extend(1u32.to_le_bytes());
        old.extend(b"k");
        old.extend(1u32.to_le_bytes());
        old.extend(b"v");
        std::fs::write(path, &old).unwrap();

        let err = Wal::replay(path).err().unwrap();
        assert_eq!(Corruption::of(&err).unwrap().damage, Damage::UnknownFormat);
        assert_eq!(std::fs::read(path).unwrap(), old);

        std::fs::remove_file(path).unwrap();
    }

    // a crash while writing the header leaves a prefix of it, and nothing acked
    #[test]
    fn test_torn_header_resets_the_log() {
        let path = "test_wal_torn_header.wal";
        std::fs::write(path, &WAL_MAGIC[..3]).unwrap();

        assert_eq!(Wal::replay(path).unwrap().len(), 0);
        Wal::open(&crate::env::std_env(), path)
            .unwrap()
            .put("a", "1")
            .unwrap();
        assert_eq!(Wal::replay(path).unwrap().len(), 1);

        std::fs::remove_file(path).unwrap();
    }

    // ---- QA adversarial tests (issue #7) ----

    fn qa_build(path: &str, n: usize) -> (Vec<(String, Option<String>)>, Vec<u64>) {
        std::fs::remove_file(path).ok();
        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        let mut recs = Vec::new();
        let mut starts = Vec::new();
        let mut pos = HEADER_LEN;
        for i in 0..n {
            let key = format!("key{i:03}");
            let val = if i % 5 == 4 {
                None
            } else {
                Some(format!("value-{i}-{}", "x".repeat(i % 7)))
            };
            match &val {
                Some(v) => wal.put(&key, v).unwrap(),
                None => wal.delete(&key).unwrap(),
            }
            let mut rec = Vec::new();
            record::encode_batch(&mut rec, 0, &[(&key, val.as_deref())]);
            starts.push(pos);
            pos += rec.len() as u64;
            recs.push((key, val));
        }
        starts.push(pos);
        (recs, starts)
    }

    fn rec_of(starts: &[u64], byte: u64) -> Option<usize> {
        if byte < HEADER_LEN {
            return None;
        }
        Some(
            starts
                .windows(2)
                .position(|w| byte >= w[0] && byte < w[1])
                .unwrap(),
        )
    }

    // Exhaustive single-byte damage across a whole multi-record WAL: replay
    // returns all records unchanged, or errors with the file untouched, or
    // (only for damage in the LAST record) drops exactly that record.
    #[test]
    fn qa_every_single_byte_flip_replays_all_or_errors() {
        let path = "qa_wal_flip_all.wal";
        let n = 20;
        let (recs, starts) = qa_build(path, n);
        let clean = std::fs::read(path).unwrap();
        for i in 0..clean.len() {
            for mask in [0x01u8, 0x80, 0xFF, 0x5A] {
                let mut bad = clean.clone();
                bad[i] ^= mask;
                std::fs::write(path, &bad).unwrap();
                match Wal::replay(path) {
                    Ok(entries) => {
                        let got: Vec<_> = entries.into_iter().map(|e| (e.key, e.value)).collect();
                        assert_eq!(
                            got[..],
                            recs[..got.len()],
                            "byte {i} mask {mask:#x}: wrong data"
                        );
                        if got.len() < n {
                            assert_eq!(
                                rec_of(&starts, i as u64),
                                Some(n - 1),
                                "byte {i} mask {mask:#x}: silently dropped to {} records",
                                got.len()
                            );
                            assert_eq!(got.len(), n - 1);
                        }
                    }
                    Err(e) => {
                        assert!(Corruption::of(&e).is_some(), "byte {i}: {e}");
                        assert_eq!(
                            std::fs::read(path).unwrap(),
                            bad,
                            "byte {i}: file modified on error"
                        );
                    }
                }
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    // Random multi-byte damage: if any fully undamaged record exists after the
    // first damaged one, replay must not succeed with fewer records.
    #[test]
    fn qa_random_multi_byte_damage_never_silently_loses_acked_records() {
        let path = "qa_wal_flip_rand.wal";
        let n = 25;
        let (recs, starts) = qa_build(path, n);
        let clean = std::fs::read(path).unwrap();
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for iter in 0..1500 {
            let mut bad = clean.clone();
            let flips = 1 + (rnd() % 5) as usize;
            let mut damaged = Vec::new();
            for _ in 0..flips {
                let at =
                    HEADER_LEN as usize + (rnd() as usize % (clean.len() - HEADER_LEN as usize));
                let mask = (rnd() % 255 + 1) as u8;
                bad[at] ^= mask;
                damaged.push(rec_of(&starts, at as u64).unwrap());
            }
            std::fs::write(path, &bad).unwrap();
            let first = *damaged.iter().min().unwrap();
            let intact_after = (first + 1..n).any(|r| !damaged.contains(&r));
            match Wal::replay(path) {
                Ok(entries) => {
                    let got: Vec<_> = entries.into_iter().map(|e| (e.key, e.value)).collect();
                    assert_eq!(got[..], recs[..got.len()], "iter {iter}: wrong data");
                    if intact_after {
                        assert_eq!(
                            got.len(),
                            n,
                            "iter {iter}: dropped acked records (damaged {damaged:?})"
                        );
                    }
                }
                Err(_) => assert_eq!(
                    std::fs::read(path).unwrap(),
                    bad,
                    "iter {iter}: file modified"
                ),
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    // fs extended the file with zeros after valid records (e.g. power loss
    // after a size update but before data). Observational: prints the outcome.
    #[test]
    fn qa_zero_filled_tail_after_valid_records() {
        let path = "qa_wal_zero_tail.wal";
        for zeros in [1usize, 4, 8, 12, 13, 4096] {
            let (recs, starts) = qa_build(path, 3);
            let mut bytes = std::fs::read(path).unwrap();
            bytes.extend(vec![0u8; zeros]);
            std::fs::write(path, &bytes).unwrap();
            let r = Wal::replay(path);
            let len_after = std::fs::metadata(path).unwrap().len();
            eprintln!(
                "QA zero tail {zeros}: {:?}, file len {} -> {}",
                r.as_ref().map(|e| e.len()).map_err(|e| e.to_string()),
                bytes.len(),
                len_after
            );
            let entries = r.unwrap();
            assert_eq!(entries.len(), recs.len());
            assert_eq!(len_after, starts[3]);
            Wal::open(&crate::env::std_env(), path)
                .unwrap()
                .put("after", "zeros")
                .unwrap();
            assert_eq!(Wal::replay(path).unwrap().len(), 4);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn qa_header_only_wal_replays_empty_and_accepts_appends() {
        let path = "qa_wal_header_only.wal";
        let header = record::header(WAL_MAGIC, 42);
        std::fs::write(path, header).unwrap();
        assert_eq!(Wal::replay(path).unwrap().len(), 0);
        assert_eq!(std::fs::read(path).unwrap(), header);
        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        wal.put("k", "v").unwrap();
        drop(wal);
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(
            &bytes[..HEADER_LEN as usize],
            &header,
            "header duplicated or missing"
        );
        let e = Wal::replay(path).unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].key, "k");
        std::fs::remove_file(path).unwrap();
    }

    // A crash tears the LAST record, whose value happens to contain the bytes
    // of a valid encoded record (user values are arbitrary utf-8). The torn
    // tail must still be truncated, not mistaken for mid-log corruption.
    #[test]
    fn qa_torn_tail_whose_value_embeds_a_valid_record() {
        let path = "qa_wal_embedded.wal";
        std::fs::remove_file(path).ok();
        // find a record whose encoding is all ascii, so it is valid utf-8
        let embedded = (0..)
            .map(|i| {
                let mut rec = Vec::new();
                record::encode(&mut rec, 0, &format!("k{i}"), Some("v"));
                rec
            })
            .find(|rec| rec.iter().all(|&b| b < 0x80))
            .unwrap();
        let value = format!("{}zz", String::from_utf8(embedded).unwrap());
        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        wal.put("a", "1").unwrap();
        wal.put("x", &value).unwrap();
        drop(wal);
        let len = std::fs::metadata(path).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(len - 1)
            .unwrap();

        let r = Wal::replay(path);
        let e = r.unwrap_or_else(|e| panic!("torn tail refused as mid-log corruption: {e}"));
        assert_eq!(e.len(), 1);
        std::fs::remove_file(path).unwrap();
    }

    // a torn max-size value made of bytes that decode as lengths everywhere:
    // the torn-tail scan must reject each offset without allocating
    #[test]
    fn test_torn_huge_value_replays_quickly() {
        let path = "test_wal_huge.wal";
        std::fs::remove_file(path).ok();
        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        wal.put("a", "1").unwrap();
        // 0x22 0 0 0 decodes as small, under-the-cap lengths at every aligned
        // offset; without the per-record head crc this scan was quadratic
        wal.put("big", &"\"\0\0\0".repeat(record::MAX_VALUE_LEN / 4))
            .unwrap();
        drop(wal);
        let len = std::fs::metadata(path).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(len - 1)
            .unwrap();

        let start = std::time::Instant::now();
        assert_eq!(Wal::replay(path).unwrap().len(), 1);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(60),
            "{:?}",
            start.elapsed()
        );

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_oversized_writes_are_refused() {
        let path = "test_wal_oversized.wal";
        std::fs::remove_file(path).ok();
        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        let big_key = "k".repeat(record::MAX_KEY_LEN + 1);
        assert_eq!(
            wal.put(&big_key, "v").unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            wal.delete(&big_key).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let big_val = "v".repeat(record::MAX_VALUE_LEN + 1);
        assert_eq!(
            wal.put("k", &big_val).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        wal.put("k", "v").unwrap();
        drop(wal);
        assert_eq!(Wal::replay(path).unwrap().len(), 1);
        std::fs::remove_file(path).unwrap();
    }

    // QA (a): every single-byte flip of the 16-byte header makes replay error
    // with the file untouched; only magic damage may say UnknownFormat
    #[test]
    fn qa_header_byte_flip_always_errors() {
        let path = "qa_wal_header_flip.wal";
        qa_build(path, 4);
        let orig = std::fs::read(path).unwrap();
        for i in 0..HEADER_LEN as usize {
            for mask in [0x01u8, 0x80, 0xFF] {
                let mut bad = orig.clone();
                bad[i] ^= mask;
                std::fs::write(path, &bad).unwrap();
                let err = match Wal::replay(path) {
                    Ok(e) => panic!(
                        "byte {i} mask {mask:#x}: replay returned {} records",
                        e.len()
                    ),
                    Err(e) => e,
                };
                let damage = Corruption::of(&err)
                    .unwrap_or_else(|| panic!("byte {i}: not a Corruption: {err}"))
                    .damage;
                if i >= 8 {
                    assert_eq!(damage, Damage::Checksum, "byte {i} mask {mask:#x}");
                }
                assert_eq!(std::fs::read(path).unwrap(), bad, "byte {i}: file modified");
                assert!(
                    Wal::open(&crate::env::std_env(), path).is_err(),
                    "byte {i}: open accepted bad header"
                );
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_zeroed_header_resets_the_log() {
        let path = "test_wal_zero_header.wal";
        std::fs::write(path, [0u8; HEADER_LEN as usize]).unwrap();

        assert_eq!(Wal::replay(path).unwrap().len(), 0);
        Wal::open(&crate::env::std_env(), path)
            .unwrap()
            .put("a", "1")
            .unwrap();
        assert_eq!(Wal::replay(path).unwrap().len(), 1);

        std::fs::remove_file(path).unwrap();
    }

    // a segment whose header never landed, later no longer the newest: the
    // header is fsynced before any record, so it never held an acked write
    #[test]
    fn headerless_older_segment_replays_as_nothing() {
        let path = "test_wal_headerless_segment.wal";
        for bytes in [&[][..], &WAL_MAGIC[..3], &[0u8; HEADER_LEN as usize][..]] {
            std::fs::write(path, bytes).unwrap();
            assert_eq!(
                Wal::read_segment(&crate::env::std_env(), path, false)
                    .unwrap()
                    .0
                    .len(),
                0
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reopened_log_reports_its_full_length() {
        let path = "test_wal_reopen_len.wal";
        let _ = std::fs::remove_file(path);
        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        wal.put("k", "v").unwrap();
        let len = wal.len();
        drop(wal);
        let wal = Wal::open(&crate::env::std_env(), path).unwrap();
        assert_eq!(wal.len(), len);
        assert_eq!(wal.len(), std::fs::metadata(path).unwrap().len());
        assert_eq!(wal.bytes_written(), 0);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_batch_at_the_size_limit_is_written_and_one_byte_past_is_refused() {
        let path = "test_wal_batch_limit.wal";
        let _ = std::fs::remove_file(path);
        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        let full = "v".repeat(record::MAX_VALUE_LEN);
        // five entries of 9 bytes besides their values
        let last = "v".repeat(record::MAX_BATCH_BODY - 3 * full.len() - 5 * 9 - 100);
        let over = format!("{last}v");
        let short = &full[..100];
        let batch = |last| {
            [
                ("a", Some(&*full)),
                ("b", Some(&*full)),
                ("c", Some(&*full)),
                ("d", Some(short)),
                ("e", Some(last)),
            ]
        };
        let before = wal.len();
        let err = wal.append_batch(&batch(&over), &mut NoTrace).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(wal.len(), before, "a refused batch writes nothing");
        wal.append_batch(&batch(&last), &mut NoTrace).unwrap();
        assert_eq!(
            wal.len() - before,
            16 + record::MAX_BATCH_BODY as u64,
            "exactly at the limit"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_version_1_log_says_so_and_takes_no_appends() {
        let path = "test_wal_v1_legacy.wal";
        std::fs::write(path, record::header(WAL_MAGIC_V1, 7)).unwrap();
        let mut wal = Wal::open(&crate::env::std_env(), path).unwrap();
        assert!(wal.is_legacy());
        assert!(wal.put("k", "v").is_err());
        assert!(!wal.is_poisoned(), "refused before writing");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_log_that_cannot_undo_a_failed_write_is_poisoned() {
        let path = "test_wal_poisoned.wal";
        let _ = std::fs::remove_file(path);
        let env = crate::env::std_env();
        let mut wal = Wal::open(&env, path).unwrap();
        assert!(!wal.is_poisoned());
        // a read-only handle: neither the write nor the cut back can work
        wal.file = env.open_read(Path::new(path)).unwrap();
        assert!(wal.put("k", "v").is_err());
        assert!(wal.is_poisoned());
        drop(wal);
        std::fs::remove_file(path).unwrap();
    }

    // only "no such file" means an empty log. Any other error has to stop the
    // open, or a log that couldn't be read would look like one with no writes
    #[test]
    fn a_log_that_cannot_be_opened_is_an_error_and_a_missing_one_is_empty() {
        let env = crate::env::std_env();
        let (entries, good) = Wal::read_segment(&env, "test_wal_missing.wal", true).unwrap();
        assert!(entries.is_empty() && good.is_empty());
        assert!(Wal::read_segment(&env, "test_wal\0bad_name.wal", true).is_err());
    }
}
