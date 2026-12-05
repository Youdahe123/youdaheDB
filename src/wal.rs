use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::record::{self, Corruption, Damage, HEADER_LEN, WAL_MAGIC};
use crate::sstable::sync_parent_dir;

// single operation in the log, None value means the key was deleted
pub struct WalEntry {
    pub key: String,
    pub value: Option<String>,
}

// append only log that writes every operation to disk before memory
pub struct Wal {
    writer: BufWriter<File>,
    path: String,
    salt: u32,
    written: u64,
}

impl Wal {
    pub fn open(path: &str) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let fresh = file.metadata()?.len() == 0;
        let mut wal = Wal {
            writer: BufWriter::new(file),
            path: path.to_string(),
            salt: 0,
            written: 0,
        };
        if fresh {
            // a new (or replay-reset) log starts with the format header. A
            // brand-new file is only durable once its directory entry is:
            // without this, power loss can drop the whole log after an ack
            wal.write_header()?;
            sync_parent_dir(Path::new(path))?;
        } else {
            let mut header = [0u8; HEADER_LEN as usize];
            File::open(path)?
                .read_exact(&mut header)
                .map_err(|_| unknown(path))?;
            wal.salt = record::parse_header(Path::new(path), &header, WAL_MAGIC)?;
        }
        Ok(wal)
    }

    // every header gets a fresh salt, so records from before a clear() can't
    // be mistaken for records of the new log
    fn write_header(&mut self) -> io::Result<()> {
        self.salt = record::new_salt();
        self.writer
            .write_all(&record::header(WAL_MAGIC, self.salt))?;
        self.written += HEADER_LEN;
        self.sync()
    }

    pub fn put(&mut self, key: &str, value: &str) -> io::Result<()> {
        self.append(key, Some(value))
    }

    pub fn delete(&mut self, key: &str) -> io::Result<()> {
        self.append(key, None)
    }

    // one write_all per record, see record.rs for the format
    fn append(&mut self, key: &str, value: Option<&str>) -> io::Result<()> {
        record::check_size(key, value)?;
        let mut rec = Vec::new();
        record::encode(&mut rec, self.salt, key, value);
        self.writer.write_all(&rec)?;
        self.written += rec.len() as u64;
        self.sync()
    }

    // flush() only hands the bytes to the OS, which may hold them in its page
    // cache for seconds — that survives a process crash but NOT power loss.
    // sync_all() forces the disk to actually store them, which is the whole
    // point of a write ahead log. It is also the slowest line in the database.
    fn sync(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        self.writer.get_ref().sync_all()
    }

    // read the entire log from disk, used on startup to rebuild state after a crash.
    //
    // Every put is fsynced before it is acked, so a crash can only tear the
    // LAST record. That splits damage into two cases:
    // - nothing intact follows it: a torn tail. Cut it off, or new appends
    //   would land behind the garbage and be unreachable on the next replay.
    // - intact records follow it: real corruption with acked data behind it.
    //   Refuse to open and leave the file untouched, so nothing is lost.
    pub fn replay(path: &str) -> io::Result<Vec<WalEntry>> {
        let file = match OpenOptions::new().read(true).write(true).open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            Err(e) => return Err(e),
        };
        let file_path = Path::new(path);
        let len = file.metadata()?.len();
        let mut reader = BufReader::new(&file);

        let mut header = vec![0u8; len.min(HEADER_LEN) as usize];
        reader.read_exact(&mut header)?;
        let magic_len = header.len().min(8);
        // all zeros: some filesystems (XFS) grow the file before the header's
        // fsync lands, so power loss there leaves zeros instead of a prefix
        let zeroed = len <= HEADER_LEN && header.iter().all(|&b| b == 0);
        if header[..magic_len] != WAL_MAGIC[..magic_len] && !zeroed {
            return Err(unknown(path));
        }
        if len < HEADER_LEN || zeroed {
            // crashed while writing the header itself: no record was ever acked
            file.set_len(0)?;
            file.sync_all()?;
            return Ok(vec![]);
        }

        // a full header that fails its crc is corruption, never a torn tail
        let salt = record::parse_header(file_path, &header, WAL_MAGIC)?;
        let mut entries = Vec::new();
        let mut pos = HEADER_LEN;

        while pos < len {
            match record::read(&mut reader, file_path, salt, pos, len) {
                Ok((key, value, size)) => {
                    entries.push(WalEntry { key, value });
                    pos += size;
                }
                Err(e) if is_torn_damage(&e) => {
                    let mut rest = Vec::new();
                    let mut f = &file;
                    f.seek(SeekFrom::Start(pos))?;
                    f.read_to_end(&mut rest)?;
                    if record::intact_record_after(&rest, salt).is_some() {
                        return Err(e);
                    }
                    eprintln!("wal: {e}, discarding the torn last {} bytes", len - pos);
                    file.set_len(pos)?;
                    file.sync_all()?;
                    break;
                }
                Err(e) => return Err(e),
            }
        }

        Ok(entries)
    }

    /// Bytes this handle has appended to the log, headers included.
    pub fn bytes_written(&self) -> u64 {
        self.written
    }

    // clear the wal after flushing to sstable
    pub fn clear(&mut self) -> io::Result<()> {
        let file = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        // the truncate is a durability-relevant write too: unsynced, power
        // loss can bring back records that are already in an sstable
        file.sync_all()?;
        self.writer = BufWriter::new(file);
        self.write_header()
    }
}

fn unknown(path: &str) -> io::Error {
    Corruption::error(Path::new(path), 0, Damage::UnknownFormat)
}

// damage a crash mid-append can produce; utf-8 errors and bad headers can't.
// Accepted risk: bit rot in the LAST acked record looks exactly like a torn
// tail and gets truncated. Postgres makes the same call.
fn is_torn_damage(e: &io::Error) -> bool {
    matches!(
        Corruption::of(e).map(|c| c.damage),
        Some(Damage::Truncated | Damage::BadLength | Damage::Checksum)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_put_and_replay() {
        let path = "test_wal_put.wal";

        let mut wal = Wal::open(path).unwrap();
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

        assert!(Wal::open(path).is_ok());
        assert!(std::path::Path::new(path).exists());

        std::fs::remove_file(path).unwrap();
    }

    // a fresh database has an empty log and must replay to an empty state
    // rather than erroring
    #[test]
    fn test_replay_empty_file() {
        let path = "test_wal_empty.wal";
        std::fs::remove_file(path).ok();

        Wal::open(path).unwrap();
        assert_eq!(Wal::replay(path).unwrap().len(), 0);

        std::fs::remove_file(path).unwrap();
    }

    // replay must return every record in write order — that ordering is what
    // makes rebuilding the memtable produce the same final state
    #[test]
    fn test_replay_preserves_write_order() {
        let path = "test_wal_order.wal";
        std::fs::remove_file(path).ok();

        let mut wal = Wal::open(path).unwrap();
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

    // clear() runs after a flush to sstable; the log must come back empty
    #[test]
    fn test_clear_empties_the_log() {
        let path = "test_wal_clear.wal";
        std::fs::remove_file(path).ok();

        let mut wal = Wal::open(path).unwrap();
        wal.put("key1", "value1").unwrap();
        wal.clear().unwrap();
        drop(wal);

        assert_eq!(Wal::replay(path).unwrap().len(), 0);

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_delete_and_replay() {
        let path = "test_wal_del.wal";

        let mut wal = Wal::open(path).unwrap();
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

        let mut wal = Wal::open(path).unwrap();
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
        Wal::open(path).unwrap().put("c", "3").unwrap();
        let entries = Wal::replay(path).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].key, "c");

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn test_flipped_byte_stops_replay_at_that_record() {
        let path = "test_wal_flip.wal";
        std::fs::remove_file(path).ok();

        let mut wal = Wal::open(path).unwrap();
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

        let mut wal = Wal::open(path).unwrap();
        wal.put("a", "1").unwrap();
        wal.put("b", "2").unwrap();
        wal.put("c", "3").unwrap();
        drop(wal);
        let mut bytes = std::fs::read(path).unwrap();
        let mut rec = Vec::new();
        record::encode(&mut rec, 0, "a", Some("1"));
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
        Wal::open(path).unwrap().put("a", "1").unwrap();
        assert_eq!(Wal::replay(path).unwrap().len(), 1);

        std::fs::remove_file(path).unwrap();
    }

    // ---- QA adversarial tests (issue #7) ----

    fn qa_build(path: &str, n: usize) -> (Vec<(String, Option<String>)>, Vec<u64>) {
        std::fs::remove_file(path).ok();
        let mut wal = Wal::open(path).unwrap();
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
            record::encode(&mut rec, 0, &key, val.as_deref());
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
            Wal::open(path).unwrap().put("after", "zeros").unwrap();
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
        let mut wal = Wal::open(path).unwrap();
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

    #[test]
    fn qa_clear_then_reopen_has_valid_header() {
        let path = "qa_wal_clear.wal";
        qa_build(path, 5);
        let mut wal = Wal::open(path).unwrap();
        wal.clear().unwrap();
        drop(wal);
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(
            (bytes.len() as u64, &bytes[..8]),
            (HEADER_LEN, &WAL_MAGIC[..])
        );
        assert_eq!(Wal::replay(path).unwrap().len(), 0);
        let mut wal = Wal::open(path).unwrap();
        wal.put("a", "1").unwrap();
        wal.clear().unwrap();
        wal.put("b", "2").unwrap();
        drop(wal);
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[..8], &WAL_MAGIC);
        let e = Wal::replay(path).unwrap();
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].key, "b");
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
        let mut wal = Wal::open(path).unwrap();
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
        let mut wal = Wal::open(path).unwrap();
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
        let mut wal = Wal::open(path).unwrap();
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
                    Wal::open(path).is_err(),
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
        Wal::open(path).unwrap().put("a", "1").unwrap();
        assert_eq!(Wal::replay(path).unwrap().len(), 1);

        std::fs::remove_file(path).unwrap();
    }
}
