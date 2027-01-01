use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};

use std::path::{Path, PathBuf};

use crate::bloom::{self, BloomFilter, BITS_PER_KEY};
use crate::env::{EnvFile, EnvRef};
use crate::memtable::{Lookup, MemTable};
use crate::record::{self, Corruption, Damage, HEADER_LEN, SST_MAGIC, SST_MAGIC_V1};
use crate::trace::{Outcome, Step, Tracer};

pub struct SSTable {
    // sparse: the first key and offset of each block, not every key (#6)
    index: Vec<(String, u64)>,
    env: EnvRef,
    path: PathBuf,
    index_offset: u64,
    salt: u32,
    len: u64,
    // None for a table written before filters existed: every key is a maybe
    filter: Option<BloomFilter>,
    // last key in the table, for leveled compaction's key ranges (#10); the
    // first is index[0]. None only for an empty table.
    largest: Option<String>,
}

pub struct SSTableIter {
    reader: BufReader<Box<dyn EnvFile>>,
    path: PathBuf,
    salt: u32,
    pos: u64,
    end: u64,
}

/// Suffix for a table that is still being written. Anything carrying it was
/// never installed, so startup can delete it.
pub const TMP_SUFFIX: &str = ".tmp";

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(TMP_SUFFIX);
    PathBuf::from(name)
}

/// A block is closed once it holds this many bytes of records. The index has
/// one entry per block, so its size follows the data, not the key count.
pub const BLOCK_SIZE: u64 = 4096;

// A block is a run of records with no framing of its own: it ends where the
// next index entry's block starts, or at the index. A dense index (every
// key, as tables before #6 were written) is just one record per block, so
// those tables read unchanged.
//
// layout (YDBSST02):
//   [header: 16][records...][index][filter][crc32: u32][filter_offset: u64][index_offset: u64]
// The crc covers index, filter and both offsets, so a damaged footer is caught
// too. YDBSST01 tables have no filter and a 12-byte footer:
//   [header: 16][records...][index][crc32: u32][index_offset: u64]
const FOOTER: u64 = 20;
const FOOTER_V1: u64 = 12;

fn index_crc(index: &[u8], index_offset: u64) -> u32 {
    let mut bytes = index.to_vec();
    bytes.extend(index_offset.to_le_bytes());
    record::crc32(&bytes)
}

fn block_crc(index: &[u8], filter: &[u8], filter_offset: u64, index_offset: u64) -> u32 {
    let mut bytes = Vec::with_capacity(index.len() + filter.len() + 16);
    bytes.extend(index);
    bytes.extend(filter);
    bytes.extend(filter_offset.to_le_bytes());
    bytes.extend(index_offset.to_le_bytes());
    record::crc32(&bytes)
}

impl SSTable {
    pub fn flush_from_memtable(
        env: &EnvRef,
        memtable: &MemTable,
        path: &Path,
    ) -> io::Result<SSTable> {
        let entries = memtable.iter().map(|(k, v)| Ok((k.as_str(), v.as_deref())));
        SSTable::write_sorted(env, entries, path)
    }

    // Written under a temp name and renamed into place, so a crash mid-write
    // can only ever leave a .tmp behind - never a truncated file under a live
    // sst name that open() then refuses to read.
    //
    // Entries must arrive in ascending key order with no duplicates, or the
    // index stops being binary searchable. Flush gets that from the btreemap,
    // compaction from the merge iterator.
    pub fn write_sorted<K, V>(
        env: &EnvRef,
        mut entries: impl Iterator<Item = io::Result<(K, Option<V>)>>,
        path: &Path,
    ) -> io::Result<SSTable>
    where
        K: AsRef<str>,
        V: AsRef<str>,
    {
        Self::write_run(env, &mut entries, path, u64::MAX)
    }

    /// Like `write_sorted`, but stops once the table's records reach `target`
    /// bytes, leaving the rest of `entries` for the next table. The cut always
    /// falls between two keys, so leveled compaction (#10) can split its output
    /// into tables of about `target` bytes with no key in two of them. Writes
    /// an empty table if `entries` is already empty; callers check first.
    pub fn write_run<K, V, I>(
        env: &EnvRef,
        entries: &mut I,
        path: &Path,
        target: u64,
    ) -> io::Result<SSTable>
    where
        K: AsRef<str>,
        V: AsRef<str>,
        I: Iterator<Item = io::Result<(K, Option<V>)>>,
    {
        let tmp_path = tmp_path(path);
        let file = env.create_truncate(&tmp_path)?;
        let mut writer = BufWriter::new(file);

        let mut index: Vec<(String, u64)> = Vec::new();
        // the filter is sized by key count, known only at the end; 8 bytes a
        // key here instead of holding every key
        let mut hashes: Vec<u64> = Vec::with_capacity(entries.size_hint().0);
        let mut block_start: Option<u64> = None;
        let salt = record::new_salt(&**env);
        writer.write_all(&record::header(SST_MAGIC, salt))?;
        let mut offset: u64 = HEADER_LEN;

        let mut buf = Vec::new();

        let mut largest: Option<String> = None;
        for entry in entries.by_ref() {
            let (key, value) = entry?;
            let key = key.as_ref();
            hashes.push(bloom::key_hash(key));
            if block_start.is_none_or(|start| offset - start >= BLOCK_SIZE) {
                index.push((key.to_string(), offset));
                block_start = Some(offset);
            }

            buf.clear();
            record::encode(&mut buf, salt, key, value.as_ref().map(|v| v.as_ref()));
            writer.write_all(&buf)?;
            offset += buf.len() as u64;
            match &mut largest {
                Some(last) => {
                    last.clear();
                    last.push_str(key);
                }
                None => largest = Some(key.to_string()),
            }
            if offset - HEADER_LEN >= target {
                break;
            }
        }

        let index_offset = offset;

        buf.clear();
        for (key, entry_offset) in &index {
            buf.extend((key.len() as u32).to_le_bytes());
            buf.extend(key.as_bytes());
            buf.extend(entry_offset.to_le_bytes());
        }
        // every key goes in, tombstones included: a delete has to be found to
        // shadow the older value below it
        let mut filter = BloomFilter::new(hashes.len(), BITS_PER_KEY);
        for h in hashes {
            filter.insert_hash(h);
        }
        let filter_bytes = filter.to_bytes();
        let filter_offset = index_offset + buf.len() as u64;
        writer.write_all(&buf)?;
        writer.write_all(&filter_bytes)?;
        writer.write_all(
            &block_crc(&buf, &filter_bytes, filter_offset, index_offset).to_le_bytes(),
        )?;
        writer.write_all(&filter_offset.to_le_bytes())?;
        writer.write_all(&index_offset.to_le_bytes())?;

        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);

        // rename is atomic but not durable on its own: the new directory entry
        // is a separate metadata write, and only syncing the directory forces it
        env.rename(&tmp_path, path)?;
        env.sync_dir(path)?;

        Ok(SSTable {
            index,
            env: env.clone(),
            path: path.to_path_buf(),
            index_offset,
            salt,
            len: filter_offset + filter_bytes.len() as u64 + FOOTER,
            filter: Some(filter),
            largest,
        })
    }

    // load the index into memory the entries stay on disk
    pub fn open(env: &EnvRef, path: &Path) -> io::Result<SSTable> {
        let mut file = env.open_read(path)?;
        let len = file.len()?;

        let mut header = [0u8; HEADER_LEN as usize];
        if len < HEADER_LEN + FOOTER_V1 {
            return Err(Corruption::error(path, 0, Damage::Truncated));
        }
        file.read_exact(&mut header)?;
        let (magic, salt) = record::parse_header_any(path, &header, &[SST_MAGIC, SST_MAGIC_V1])?;
        let v1 = magic == SST_MAGIC_V1;
        let footer_len = if v1 { FOOTER_V1 } else { FOOTER };
        if len < HEADER_LEN + footer_len {
            return Err(Corruption::error(path, 0, Damage::Truncated));
        }

        file.seek(SeekFrom::Start(len - footer_len))?;
        let mut footer = vec![0u8; footer_len as usize];
        file.read_exact(&mut footer)?;
        let u64_at = |at: usize| u64::from_le_bytes(footer[at..at + 8].try_into().unwrap());
        let index_offset = u64_at(footer.len() - 8);
        let filter_offset = if v1 { len - footer_len } else { u64_at(4) };
        let crc = u32::from_le_bytes(footer[..4].try_into().unwrap());

        if index_offset < HEADER_LEN
            || index_offset > filter_offset
            || filter_offset > len - footer_len
        {
            return Err(Corruption::error(path, len - 8, Damage::BadFooter));
        }

        // index (and filter) checked against the crc before trusting a single
        // length inside them
        let mut block = vec![0u8; (len - footer_len - index_offset) as usize];
        file.seek(SeekFrom::Start(index_offset))?;
        file.read_exact(&mut block)?;
        let (index_bytes, filter_bytes) = block.split_at((filter_offset - index_offset) as usize);
        let expected = if v1 {
            index_crc(index_bytes, index_offset)
        } else {
            block_crc(index_bytes, filter_bytes, filter_offset, index_offset)
        };
        if !record::crc_matches(crc, expected) {
            return Err(Corruption::error(path, index_offset, Damage::Checksum));
        }
        let filter = if v1 {
            None
        } else {
            Some(
                BloomFilter::from_bytes(filter_bytes)
                    .map_err(|_| Corruption::error(path, filter_offset, Damage::BadFooter))?,
            )
        };
        let index_len = index_bytes.len() as u64;
        let mut reader = index_bytes;

        let mut index = Vec::new();
        let mut consumed: u64 = 0;

        while consumed < index_len {
            let too_long = || Corruption::error(path, index_offset + consumed, Damage::BadLength);
            let mut len_buf = [0u8; 4];
            reader.read_exact(&mut len_buf).map_err(|_| too_long())?;
            let key_len = u32::from_le_bytes(len_buf) as usize;
            // the key, and the 8-byte offset after it
            if reader.len().saturating_sub(key_len) < 8 {
                return Err(too_long());
            }

            let mut key_buf = vec![0u8; key_len];
            reader.read_exact(&mut key_buf)?;
            let key = String::from_utf8(key_buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

            let mut offset_buf = [0u8; 8];
            reader.read_exact(&mut offset_buf)?;
            let offset = u64::from_le_bytes(offset_buf);

            // blocks start in order inside the record region, keys ascending,
            // or a lookup would read the wrong range
            let in_order = index
                .last()
                .is_none_or(|(prev, prev_off): &(String, u64)| *prev < key && *prev_off < offset);
            if !in_order || offset < HEADER_LEN || offset >= index_offset {
                return Err(Corruption::error(
                    path,
                    index_offset + consumed,
                    Damage::BadFooter,
                ));
            }
            index.push((key, offset));
            consumed += (4 + key_len + 8) as u64;
        }
        // the blocks must cover the whole record region from its first byte,
        // or get would miss records that compaction's full scan still sees
        let covered = match index.first() {
            Some(&(_, first)) => first == HEADER_LEN,
            None => index_offset == HEADER_LEN,
        };
        if !covered {
            return Err(Corruption::error(path, index_offset, Damage::BadFooter));
        }

        // the last key, for leveled compaction's key ranges (#10): one read of
        // the last block, every record checksummed on the way
        let largest = match index.last() {
            None => None,
            Some(&(_, start)) => {
                let mut block = vec![0u8; (index_offset - start) as usize];
                file.seek(SeekFrom::Start(start))?;
                file.read_exact(&mut block)?;
                let mut reader = &block[..];
                let (mut pos, mut last) = (start, None);
                while pos < index_offset {
                    let (k, _, size) = record::read(&mut reader, path, salt, pos, index_offset)?;
                    pos += size;
                    last = Some(k);
                }
                last
            }
        };

        Ok(SSTable {
            index,
            env: env.clone(),
            path: path.to_path_buf(),
            index_offset,
            salt,
            len,
            filter,
            largest,
        })
    }

    // Bloom filter, then a binary search of the sparse index for the one
    // block that could hold the key: the last whose first key is <= it. That
    // block comes off disk in a single read and is scanned in memory.
    // `level` and `table` say where this table sits, for the trace.
    pub(crate) fn get_with<T: Tracer>(
        &self,
        key: &str,
        level: u8,
        table: u64,
        tracer: &mut T,
    ) -> io::Result<Lookup> {
        let began = tracer.now();
        if !self.may_contain(key) {
            tracer.step(began, || Step::BloomSkip { level, table });
            return Ok(Lookup::NotFound);
        }
        let i = self
            .index
            .partition_point(|(first, _)| first.as_str() <= key);
        if i == 0 {
            tracer.step(began, || Step::RangeSkip { level, table });
            return Ok(Lookup::NotFound); // before the table's first key
        }
        let start = self.index[i - 1].1;
        let end = self.index.get(i).map_or(self.index_offset, |&(_, off)| off);
        let found = self.search_block(key, start, end);
        tracer.step(began, || Step::BlockRead {
            level,
            table,
            offset: start,
            bytes: end - start,
            outcome: Outcome::of(&found),
        });
        found
    }

    #[cfg(test)]
    pub fn get(&self, key: &str) -> io::Result<Lookup> {
        self.get_with(key, 0, 0, &mut crate::trace::NoTrace)
    }

    fn search_block(&self, key: &str, start: u64, end: u64) -> io::Result<Lookup> {
        let mut block = vec![0u8; (end - start) as usize];
        let mut file = self.env.open_read(&self.path)?;
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut block)?;

        let mut reader = &block[..];
        let mut pos = start;
        while pos < end {
            let (k, value, size) = record::read(&mut reader, &self.path, self.salt, pos, end)?;
            match k.as_str().cmp(key) {
                std::cmp::Ordering::Less => pos += size,
                std::cmp::Ordering::Equal => {
                    return Ok(value.map_or(Lookup::Deleted, Lookup::Found))
                }
                std::cmp::Ordering::Greater => break,
            }
        }
        Ok(Lookup::NotFound)
    }

    /// Bytes the in-memory index holds: keys plus offsets and per-entry
    /// overhead. One entry per block, so it scales with data, not keys.
    pub fn index_memory(&self) -> usize {
        self.index
            .iter()
            .map(|(k, _)| k.capacity() + std::mem::size_of::<(String, u64)>())
            .sum()
    }

    /// First key in the table; None only if it is empty.
    pub fn smallest(&self) -> Option<&str> {
        self.index.first().map(|(k, _)| k.as_str())
    }

    /// Last key in the table; None only if it is empty.
    pub fn largest(&self) -> Option<&str> {
        self.largest.as_deref()
    }

    /// False only when the key is certainly not in this table.
    pub fn may_contain(&self, key: &str) -> bool {
        self.filter.as_ref().is_none_or(|f| f.may_contain(key))
    }

    /// After the file was renamed (a flush re-ided past a compaction, #17).
    pub(crate) fn set_path(&mut self, path: PathBuf) {
        self.path = path;
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Size of the file on disk.
    pub fn file_len(&self) -> u64 {
        self.len
    }

    pub fn iter_entries(&self) -> io::Result<SSTableIter> {
        self.iter_from(None)
    }

    /// Entries from the block that could hold `start` onward: the last block
    /// whose first key is <= it, found in the sparse index. Keys before
    /// `start` in that one block are still yielded; the caller skips them.
    pub fn iter_from(&self, start: Option<&str>) -> io::Result<SSTableIter> {
        let pos = match start {
            None => HEADER_LEN,
            Some(start) => {
                let i = self
                    .index
                    .partition_point(|(first, _)| first.as_str() <= start);
                // i == 0: start is before the table's first key
                i.checked_sub(1).map_or(HEADER_LEN, |b| self.index[b].1)
            }
        };
        let mut file = self.env.open_read(&self.path)?;
        file.seek(SeekFrom::Start(pos))?;
        Ok(SSTableIter {
            reader: BufReader::new(file),
            path: self.path.clone(),
            salt: self.salt,
            pos,
            end: self.index_offset,
        })
    }
}

impl Iterator for SSTableIter {
    type Item = io::Result<(String, Option<String>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.end {
            return None;
        }
        match record::read(&mut self.reader, &self.path, self.salt, self.pos, self.end) {
            Ok((key, value, size)) => {
                self.pos += size;
                Some(Ok((key, value)))
            }
            Err(e) => {
                self.pos = self.end;
                Some(Err(e))
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;
    #[allow(unused_imports)]
    use std::fs::{self, File, OpenOptions};

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("sstable_test_{name}.sst"))
    }

    fn expect_found(lookup: Lookup) -> String {
        match lookup {
            Lookup::Found(value) => value,
            Lookup::Deleted => panic!("expected Found, got Deleted"),
            Lookup::NotFound => panic!("expected Found, got NotFound"),
        }
    }

    #[test]
    fn test_flush_then_read_back_every_key() {
        let path = temp_path("readback");

        let mut mt = MemTable::new();
        mt.put("a".to_string(), "1".to_string());
        mt.put("b".to_string(), "2".to_string());
        mt.put("c".to_string(), "3".to_string());
        let sst = SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();

        assert_eq!(expect_found(sst.get("a").unwrap()), "1");
        assert_eq!(expect_found(sst.get("b").unwrap()), "2");
        assert_eq!(expect_found(sst.get("c").unwrap()), "3");

        std::fs::remove_file(&path).unwrap();
    }

    // the btreemap does the sorting, but the flush has to preserve it or the
    // index stops being binary searchable
    #[test]
    fn test_entries_are_sorted_regardless_of_insert_order() {
        let path = temp_path("sorted");

        let mut mt = MemTable::new();
        for key in ["m", "a", "z", "d", "q"] {
            mt.put(key.to_string(), "v".to_string());
        }
        SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();

        let keys: Vec<String> = SSTable::open(&crate::env::std_env(), &path)
            .unwrap()
            .iter_entries()
            .unwrap()
            .map(|entry| entry.unwrap().0)
            .collect();
        assert_eq!(keys, vec!["a", "d", "m", "q", "z"]);

        std::fs::remove_file(&path).unwrap();
    }

    // Deleted stops the read path, NotFound tells it to keep looking in older
    // files. Collapsing them here resurrects the key.
    #[test]
    fn test_tombstone_reads_back_as_deleted() {
        let path = temp_path("tombstone");

        let mut mt = MemTable::new();
        mt.put("gone".to_string(), "value".to_string());
        mt.delete("gone");
        SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();

        let sst = SSTable::open(&crate::env::std_env(), &path).unwrap();
        assert!(matches!(sst.get("gone").unwrap(), Lookup::Deleted));

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn test_absent_key_reads_back_as_not_found() {
        let path = temp_path("absent");

        let mut mt = MemTable::new();
        mt.put("b".to_string(), "2".to_string());
        mt.put("d".to_string(), "4".to_string());
        let sst = SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();

        assert!(matches!(sst.get("a").unwrap(), Lookup::NotFound));
        assert!(matches!(sst.get("c").unwrap(), Lookup::NotFound));
        assert!(matches!(sst.get("z").unwrap(), Lookup::NotFound));

        std::fs::remove_file(&path).unwrap();
    }

    // the footer is the only way back to the index, so an off by one in the
    // offset math shows up here and nowhere else
    #[test]
    fn test_open_round_trips_a_flushed_file() {
        let path = temp_path("roundtrip");

        let mut mt = MemTable::new();
        mt.put("key1".to_string(), "value1".to_string());
        mt.put("key2".to_string(), "value2".to_string());
        mt.delete("key3");
        let written = SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();

        let reopened = SSTable::open(&crate::env::std_env(), &path).unwrap();
        assert_eq!(written.index, reopened.index);
        assert_eq!(written.index_offset, reopened.index_offset);
        assert_eq!(expect_found(reopened.get("key2").unwrap()), "value2");

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn iter_from_starts_at_the_block_that_could_hold_the_start() {
        let path = temp_path("iter_from");
        let mut mt = MemTable::new();
        for i in 0..1_000 {
            mt.put(format!("k{i:04}"), "v".repeat(60));
        }
        let t = SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();
        let all: Vec<String> = t.iter_entries().unwrap().map(|e| e.unwrap().0).collect();
        assert!(t.index.len() > 10, "needs many blocks");
        for start in [
            "", "a", "k0000", "k0001", "k0500", "k05005", "k0999", "k1", "z",
        ] {
            let got: Vec<String> = t
                .iter_from(Some(start))
                .unwrap()
                .map(|e| e.unwrap().0)
                .collect();
            let want: Vec<&String> = all.iter().filter(|k| k.as_str() >= start).collect();
            let skipped_too_little: Vec<&String> =
                got.iter().filter(|k| k.as_str() < start).collect();
            // everything at or after start, in order, after at most one
            // block's worth of earlier keys
            assert_eq!(
                got.iter()
                    .filter(|k| k.as_str() >= start)
                    .collect::<Vec<_>>(),
                want
            );
            assert!(skipped_too_little.len() < 100, "start {start:?}");
        }
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_iter_entries_stops_before_the_index_block() {
        let path = temp_path("scan");

        let mut mt = MemTable::new();
        mt.put("a".to_string(), "1".to_string());
        mt.put("b".to_string(), "2".to_string());
        mt.delete("c");
        SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();

        let entries: Vec<(String, Option<String>)> = SSTable::open(&crate::env::std_env(), &path)
            .unwrap()
            .iter_entries()
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();

        assert_eq!(
            entries,
            vec![
                ("a".to_string(), Some("1".to_string())),
                ("b".to_string(), Some("2".to_string())),
                ("c".to_string(), None),
            ]
        );

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn test_empty_memtable_flushes_and_opens() {
        let path = temp_path("empty");

        let mt = MemTable::new();
        SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();

        let sst = SSTable::open(&crate::env::std_env(), &path).unwrap();
        assert!(sst.index.is_empty());
        assert_eq!(sst.iter_entries().unwrap().count(), 0);
        assert!(matches!(sst.get("anything").unwrap(), Lookup::NotFound));

        std::fs::remove_file(&path).unwrap();
    }

    // a flipped bit in the data must surface as InvalidData on get and scan,
    // and one in the index must stop open() before it trusts any length
    #[test]
    fn test_flipped_byte_is_reported_not_returned() {
        let path = temp_path("flip");
        let mut mt = MemTable::new();
        mt.put("key1".to_string(), "value1".to_string());
        let table = SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();
        let clean = std::fs::read(&path).unwrap();

        let mut bad = clean.clone();
        bad[HEADER_LEN as usize + 2] ^= 0x01;
        std::fs::write(&path, &bad).unwrap();
        let err = table.get("key1").err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(table.iter_entries().unwrap().next().unwrap().is_err());

        let mut bad = clean;
        bad[table.index_offset as usize + 2] ^= 0x01;
        std::fs::write(&path, &bad).unwrap();
        let err = SSTable::open(&crate::env::std_env(), &path).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        std::fs::remove_file(&path).unwrap();
    }

    // the footer's index_offset is covered by the crc: a flip there that still
    // points inside the file must fail open() as corruption
    #[test]
    fn test_flipped_footer_is_corruption() {
        let path = temp_path("footer");
        let mut mt = MemTable::new();
        mt.put("key1".to_string(), "value1".to_string());
        mt.put("key2".to_string(), "value2".to_string());
        SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();

        let mut bad = std::fs::read(&path).unwrap();
        let last = bad.len() - 8;
        bad[last] ^= 0x01; // index_offset off by one, still inside the file
        std::fs::write(&path, &bad).unwrap();
        let err = SSTable::open(&crate::env::std_env(), &path).err().unwrap();
        assert!(Corruption::of(&err).is_some(), "{err}");

        std::fs::remove_file(&path).unwrap();
    }

    // a table from before the header existed is refused, never misparsed
    #[test]
    fn test_old_format_table_is_refused() {
        let path = temp_path("old");
        let mut mt = MemTable::new();
        mt.put("key1".to_string(), "value1".to_string());
        SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[HEADER_LEN as usize..]).unwrap();

        let err = SSTable::open(&crate::env::std_env(), &path).err().unwrap();
        assert_eq!(Corruption::of(&err).unwrap().damage, Damage::UnknownFormat);

        std::fs::remove_file(&path).unwrap();
    }

    // ---- QA adversarial tests (issue #7) ----

    // every truncation below header + footer (20 bytes) is a Truncated
    // corruption, never a panic or an attempt to allocate from garbage
    #[test]
    fn qa_sstable_truncated_below_20_bytes_is_corruption() {
        let path = temp_path("qa_short");
        let mut mt = MemTable::new();
        mt.put("key1".to_string(), "value1".to_string());
        SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();
        let full = std::fs::read(&path).unwrap();
        for n in 0..20 {
            std::fs::write(&path, &full[..n]).unwrap();
            let err = SSTable::open(&crate::env::std_env(), &path)
                .err()
                .unwrap_or_else(|| panic!("len {n} opened"));
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "len {n}");
            assert_eq!(
                Corruption::of(&err).unwrap().damage,
                Damage::Truncated,
                "len {n}"
            );
        }
        // and every truncation of a real table, at any length, fails cleanly
        for n in 20..full.len() {
            std::fs::write(&path, &full[..n]).unwrap();
            let err = SSTable::open(&crate::env::std_env(), &path)
                .err()
                .unwrap_or_else(|| panic!("len {n} opened"));
            assert!(Corruption::of(&err).is_some(), "len {n}: {err}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    // an empty table (header + empty index + crc + offset) is exactly 20 bytes
    #[test]
    fn qa_sstable_empty_table_round_trips() {
        let path = temp_path("qa_empty");
        let mt = MemTable::new();
        match SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path) {
            Ok(_) => {
                let t = SSTable::open(&crate::env::std_env(), &path).unwrap();
                assert_eq!(t.iter_entries().unwrap().count(), 0);
            }
            Err(e) => eprintln!("QA empty flush refused: {e}"),
        }
        std::fs::remove_file(&path).ok();
    }

    // QA (c): a flipped salt byte in the header fails open with Corruption
    #[test]
    fn qa_sstable_salt_flip_is_corruption() {
        let path = temp_path("qa_salt");
        let mut mt = MemTable::new();
        mt.put("key1".to_string(), "value1".to_string());
        mt.put("key2".to_string(), "value2".to_string());
        SSTable::flush_from_memtable(&crate::env::std_env(), &mt, &path).unwrap();
        let orig = std::fs::read(&path).unwrap();
        for i in 8..12 {
            let mut bad = orig.clone();
            bad[i] ^= 0x01;
            std::fs::write(&path, &bad).unwrap();
            let err = SSTable::open(&crate::env::std_env(), &path)
                .err()
                .unwrap_or_else(|| panic!("salt byte {i} flipped, table opened"));
            assert_eq!(
                Corruption::of(&err).map(|c| c.damage),
                Some(Damage::Checksum),
                "salt byte {i}: {err}"
            );
        }
        std::fs::remove_file(&path).unwrap();
    }

    fn table_of(name: &str, entries: &[(&str, Option<&str>)]) -> (SSTable, PathBuf) {
        let path = temp_path(name);
        let t = SSTable::write_sorted(
            &crate::env::std_env(),
            entries.iter().map(|&(k, v)| Ok((k, v))),
            &path,
        )
        .unwrap();
        (t, path)
    }

    // Interior odd keys fall inside real candidate blocks, so with the backing
    // file removed only the Bloom filter prevents a block read; disabling it
    // forces the same lookup to try opening the file.
    #[test]
    fn bloom_rejection_skips_the_candidate_block_read() {
        let rows = numbered(1_000);
        let written = write_numbered("bloom_skip_block", &rows);
        let mut table = SSTable::open(&crate::env::std_env(), written.path()).unwrap();
        assert!(table.index.len() > 1, "expected multiple sparse blocks");
        assert!(
            rows.iter().all(|(k, _)| table.may_contain(k)),
            "no false negatives"
        );

        // Stored keys are even, so each interior odd key maps to a candidate block.
        let misses: Vec<String> = (0..rows.len() - 1)
            .map(|i| format!("key{:06}", i * 2 + 1))
            .collect();
        let rejected: Vec<&str> = misses
            .iter()
            .map(String::as_str)
            .filter(|key| !table.may_contain(key))
            .collect();
        assert!(
            rejected.len() > 950,
            "only {} of {} misses rejected by Bloom filter",
            rejected.len(),
            misses.len()
        );

        fs::remove_file(table.path()).unwrap();
        for key in &rejected {
            assert!(
                matches!(table.get(key), Ok(Lookup::NotFound)),
                "Bloom rejection should avoid opening the SSTable for {key}"
            );
        }

        table.filter = None;
        assert!(
            matches!(table.get(rejected[0]), Err(err) if err.kind() == io::ErrorKind::NotFound),
            "the same lookup should need the SSTable file with the filter disabled"
        );
    }

    // a tombstone has to pass the filter, or the value it deletes comes back
    #[test]
    fn tombstones_are_in_the_filter() {
        let (t, path) = table_of("bloom_tombstone", &[("gone", None), ("kept", Some("v"))]);
        let t = SSTable::open(&crate::env::std_env(), t.path()).unwrap();
        assert!(t.may_contain("gone"));
        assert!(matches!(t.get("gone").unwrap(), Lookup::Deleted));
        fs::remove_file(path).unwrap();
    }

    // tables written before #5 have no filter and a 12-byte footer; they
    // still open and every key is a maybe
    #[test]
    fn version_1_table_without_a_filter_still_reads() {
        let path = temp_path("v1_table");
        let salt = 0x1234_5678;
        let mut bytes = record::header(SST_MAGIC_V1, salt).to_vec();
        let mut index = Vec::new();
        for (k, v) in [("a", Some("1")), ("b", None), ("c", Some("3"))] {
            let offset = bytes.len() as u64;
            record::encode(&mut bytes, salt, k, v);
            index.extend((k.len() as u32).to_le_bytes());
            index.extend(k.as_bytes());
            index.extend(offset.to_le_bytes());
        }
        let index_offset = bytes.len() as u64;
        bytes.extend(&index);
        bytes.extend(index_crc(&index, index_offset).to_le_bytes());
        bytes.extend(index_offset.to_le_bytes());
        fs::write(&path, &bytes).unwrap();

        let t = SSTable::open(&crate::env::std_env(), &path).unwrap();
        assert!(t.may_contain("anything"));
        assert_eq!(expect_found(t.get("a").unwrap()), "1");
        assert!(matches!(t.get("b").unwrap(), Lookup::Deleted));
        assert!(matches!(t.get("z").unwrap(), Lookup::NotFound));
        assert_eq!(t.iter_entries().unwrap().count(), 3);
        fs::remove_file(path).unwrap();
    }

    // a flipped byte anywhere in the filter is caught by the footer crc
    #[test]
    fn flipped_filter_byte_is_corruption() {
        let (t, path) = table_of("bloom_flip", &[("a", Some("1")), ("b", Some("2"))]);
        let len = t.file_len();
        let filter_offset = {
            let bytes = fs::read(&path).unwrap();
            u64::from_le_bytes(
                bytes[(len - 16) as usize..(len - 8) as usize]
                    .try_into()
                    .unwrap(),
            )
        };
        for at in filter_offset..len - FOOTER {
            let mut bytes = fs::read(&path).unwrap();
            bytes[at as usize] ^= 0x01;
            let flipped = temp_path("bloom_flip_copy");
            fs::write(&flipped, &bytes).unwrap();
            let err = SSTable::open(&crate::env::std_env(), &flipped)
                .err()
                .expect("flip not caught");
            assert!(Corruption::of(&err).is_some(), "{err}");
            fs::remove_file(flipped).unwrap();
        }
        fs::remove_file(path).unwrap();
    }

    // QA #5 (d): crafted filter_offset/index_offset with the crc recomputed
    // over whatever the crafted offsets select, so only the offset checks and
    // parsers stand between the file and a panic. Every case must be Err.
    #[test]
    fn qa_crafted_v2_footer_offsets_error_never_panic() {
        let entries: Vec<(String, Option<String>)> = (0..50)
            .map(|i| (format!("key{i:03}"), Some(format!("value{i}"))))
            .collect();
        let path = temp_path("qa_crafted_footer");
        let t = SSTable::write_sorted(&crate::env::std_env(), entries.into_iter().map(Ok), &path)
            .unwrap();
        let good = fs::read(&path).unwrap();
        let len = good.len() as u64;
        assert_eq!(len, t.file_len());
        let body = len - FOOTER;
        let real_index = u64::from_le_bytes(good[(len - 8) as usize..].try_into().unwrap());
        let real_filter = u64::from_le_bytes(
            good[(len - 16) as usize..(len - 8) as usize]
                .try_into()
                .unwrap(),
        );

        let cases: Vec<(&str, u64, u64)> = vec![
            ("filter before index", real_index - 1, real_index),
            ("swapped", real_index, real_filter),
            ("index inside header", real_filter, 0),
            ("index at 15", real_filter, HEADER_LEN - 1),
            ("filter past footer", body + 1, real_index),
            ("filter u64::MAX", u64::MAX, real_index),
            ("index u64::MAX", real_filter, u64::MAX),
            ("both u64::MAX", u64::MAX, u64::MAX),
            ("index at records start", real_filter, HEADER_LEN),
            ("index mid-record", real_filter, HEADER_LEN + 5),
            ("filter mid-index", real_index + 3, real_index),
            ("filter one byte before end", body - 1, real_index),
            ("empty filter", body, real_index),
            ("both at footer", body, body),
            ("index one past filter", real_filter, real_filter + 1),
        ];
        let mut failures = Vec::new();
        for (name, filter_offset, index_offset) in cases {
            let mut bytes = good[..body as usize].to_vec();
            let crc = if index_offset <= filter_offset && filter_offset <= body {
                block_crc(
                    &good[index_offset as usize..filter_offset as usize],
                    &good[filter_offset as usize..body as usize],
                    filter_offset,
                    index_offset,
                )
            } else {
                // offsets out of the file: the reader must refuse before
                // slicing, so any crc will do
                0xdead_beef
            };
            bytes.extend(crc.to_le_bytes());
            bytes.extend(filter_offset.to_le_bytes());
            bytes.extend(index_offset.to_le_bytes());
            let crafted = temp_path("qa_crafted_footer_copy");
            fs::write(&crafted, &bytes).unwrap();
            match std::panic::catch_unwind(|| SSTable::open(&crate::env::std_env(), &crafted)) {
                Err(_) => failures.push(format!("{name}: PANIC")),
                Ok(Ok(t)) => failures.push(format!(
                    "{name}: opened Ok with {} index entries",
                    t.index.len()
                )),
                Ok(Err(_)) => {}
            }
            fs::remove_file(&crafted).unwrap();
        }
        fs::remove_file(&path).unwrap();
        assert!(
            failures.is_empty(),
            "crafted footers not refused: {failures:#?}"
        );
    }

    fn numbered(n: usize) -> Vec<(String, String)> {
        (0..n)
            .map(|i| {
                (
                    format!("key{:06}", i * 2),
                    format!("value-{i}-{}", "x".repeat(40)),
                )
            })
            .collect()
    }

    fn write_numbered(name: &str, rows: &[(String, String)]) -> SSTable {
        let path = temp_path(name);
        SSTable::write_sorted(
            &crate::env::std_env(),
            rows.iter().map(|(k, v)| Ok((k.as_str(), Some(v.as_str())))),
            &path,
        )
        .unwrap()
    }

    // every key found through the sparse index, and keys between them (odd
    // numbers) missing, with the filter switched off so each miss really
    // scans its block
    #[test]
    fn sparse_index_finds_every_key_and_rejects_the_gaps() {
        let rows = numbered(10_000);
        let t = write_numbered("sparse_lookup", &rows);
        let mut t = SSTable::open(&crate::env::std_env(), t.path()).unwrap();
        assert!(
            t.index.len() > 50 && t.index.len() < rows.len() / 20,
            "{} blocks",
            t.index.len()
        );
        t.filter = None;
        for (k, v) in &rows {
            assert_eq!(expect_found(t.get(k).unwrap()), *v, "{k}");
        }
        for i in 0..10_000 {
            let gap = format!("key{:06}", i * 2 + 1);
            assert!(matches!(t.get(&gap).unwrap(), Lookup::NotFound), "{gap}");
        }
        for outside in ["", "a", "key", "key999999", "zzz"] {
            assert!(
                matches!(t.get(outside).unwrap(), Lookup::NotFound),
                "{outside}"
            );
        }
        fs::remove_file(t.path()).unwrap();
    }

    // acceptance for #6: index memory far below one entry per key
    #[test]
    fn sparse_index_memory_is_far_below_dense() {
        let rows = numbered(10_000);
        let t = write_numbered("sparse_memory", &rows);
        let dense: usize = rows
            .iter()
            .map(|(k, _)| k.len() + std::mem::size_of::<(String, u64)>())
            .sum();
        let sparse = t.index_memory();
        eprintln!(
            "10k keys: sparse index {sparse} B in {} blocks, dense {dense} B",
            t.index.len()
        );
        assert!(sparse * 20 < dense, "sparse {sparse} B vs dense {dense} B");
        fs::remove_file(t.path()).unwrap();
    }

    // a record bigger than a block gets a block to itself and still reads
    #[test]
    fn value_larger_than_a_block_reads_back() {
        let big = "b".repeat(3 * BLOCK_SIZE as usize);
        let path = temp_path("sparse_big");
        let rows = [
            ("a", Some("small")),
            ("b", Some(big.as_str())),
            ("c", None),
            ("d", Some("after")),
        ];
        let t = SSTable::write_sorted(
            &crate::env::std_env(),
            rows.iter().map(|&(k, v)| Ok((k, v))),
            &path,
        )
        .unwrap();
        let t = SSTable::open(&crate::env::std_env(), t.path()).unwrap();
        assert_eq!(expect_found(t.get("b").unwrap()), big);
        assert_eq!(expect_found(t.get("a").unwrap()), "small");
        assert!(matches!(t.get("c").unwrap(), Lookup::Deleted));
        assert_eq!(expect_found(t.get("d").unwrap()), "after");
        fs::remove_file(path).unwrap();
    }

    // index entries out of order would send lookups to the wrong block; even
    // with a matching crc, open refuses them
    #[test]
    fn out_of_order_index_is_refused() {
        let path = temp_path("sparse_disorder");
        let salt = 0x0bad_cafe;
        let mut bytes = record::header(SST_MAGIC_V1, salt).to_vec();
        let mut offsets = Vec::new();
        for (k, v) in [("a", "1"), ("b", "2")] {
            offsets.push((k, bytes.len() as u64));
            record::encode(&mut bytes, salt, k, Some(v));
        }
        offsets.reverse(); // b before a
        let index_offset = bytes.len() as u64;
        let mut index = Vec::new();
        for (k, off) in offsets {
            index.extend((k.len() as u32).to_le_bytes());
            index.extend(k.as_bytes());
            index.extend(off.to_le_bytes());
        }
        bytes.extend(&index);
        bytes.extend(index_crc(&index, index_offset).to_le_bytes());
        bytes.extend(index_offset.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        let err = SSTable::open(&crate::env::std_env(), &path)
            .err()
            .expect("disordered index accepted");
        assert!(Corruption::of(&err).is_some(), "{err}");
        fs::remove_file(path).unwrap();
    }

    // a crc-valid index that skips the first record, or is empty over a
    // non-empty record region, would hide records from get
    #[test]
    fn index_that_misses_records_is_refused() {
        let salt = 0x0bad_f00d;
        for skip in [1usize, 2] {
            let path = temp_path(&format!("sparse_uncovered_{skip}"));
            let mut bytes = record::header(SST_MAGIC_V1, salt).to_vec();
            let mut offsets = Vec::new();
            for (k, v) in [("a", "1"), ("b", "2")] {
                offsets.push((k, bytes.len() as u64));
                record::encode(&mut bytes, salt, k, Some(v));
            }
            let index_offset = bytes.len() as u64;
            let mut index = Vec::new();
            for (k, off) in offsets.into_iter().skip(skip) {
                index.extend((k.len() as u32).to_le_bytes());
                index.extend(k.as_bytes());
                index.extend(off.to_le_bytes());
            }
            bytes.extend(&index);
            bytes.extend(index_crc(&index, index_offset).to_le_bytes());
            bytes.extend(index_offset.to_le_bytes());
            fs::write(&path, &bytes).unwrap();
            let err = SSTable::open(&crate::env::std_env(), &path)
                .err()
                .expect("uncovered records accepted");
            assert!(Corruption::of(&err).is_some(), "{err}");
            fs::remove_file(path).unwrap();
        }
    }

    // a version 1 table with valid checksums, holding `a` and `b`, around
    // whatever index `index` makes from their two offsets and the index's own
    fn crafted(name: &str, index: impl Fn(u64, u64, u64) -> Vec<u8>) -> (PathBuf, u64) {
        let mut bytes = record::header(SST_MAGIC_V1, 7).to_vec();
        let a = bytes.len() as u64;
        record::encode(&mut bytes, 7, "a", Some("1"));
        let b = bytes.len() as u64;
        record::encode(&mut bytes, 7, "b", Some("2"));
        let index_offset = bytes.len() as u64;
        let index = index(a, b, index_offset);
        bytes.extend(&index);
        bytes.extend(index_crc(&index, index_offset).to_le_bytes());
        bytes.extend(index_offset.to_le_bytes());
        let path = temp_path(name);
        fs::write(&path, &bytes).unwrap();
        (path, index_offset)
    }

    fn index_entry(key: &str, offset: u64) -> Vec<u8> {
        let mut e = (key.len() as u32).to_le_bytes().to_vec();
        e.extend(key.as_bytes());
        e.extend(offset.to_le_bytes());
        e
    }

    fn open_damage(path: &Path) -> (u64, Damage) {
        let err = SSTable::open(&crate::env::std_env(), path).err().unwrap();
        let c = Corruption::of(&err).unwrap_or_else(|| panic!("not corruption: {err}"));
        (c.offset, c.damage)
    }

    #[test]
    fn an_index_entry_pointing_at_the_wrong_place_is_refused_where_it_is() {
        type Second = fn(u64, u64, u64) -> (&'static str, u64);
        let cases: [(&str, Second); 5] = [
            ("the same key twice", |_, b, _| ("a", b)),
            ("a smaller key", |_, b, _| ("Z", b)),
            ("the same offset twice", |a, _, _| ("b", a)),
            ("an offset inside the header", |_, _, _| ("b", 8)),
            ("an offset past the records", |_, _, end| ("b", end)),
        ];
        for (what, second) in cases {
            let (path, index_offset) = crafted("bad_entry", |a, b, end| {
                let (key, offset) = second(a, b, end);
                [index_entry("a", a), index_entry(key, offset)].concat()
            });
            // the first entry is 13 bytes
            let want = (index_offset + 13, Damage::BadFooter);
            assert_eq!(open_damage(&path), want, "{what}");
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn an_index_cut_inside_an_entry_is_corruption() {
        // inside the key's length, the key, and the offset after it
        for keep in [2, 4, 5, 12] {
            let (path, index_offset) = crafted("cut_entry", |a, b, _| {
                [&index_entry("a", a)[..], &index_entry("b", b)[..keep]].concat()
            });
            let want = (index_offset + 13, Damage::BadLength);
            assert_eq!(open_damage(&path), want, "{keep} bytes");
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn a_damaged_version_1_index_fails_its_checksum() {
        let (path, index_offset) = crafted("v1_flip", |a, b, _| {
            [index_entry("a", a), index_entry("b", b)].concat()
        });
        SSTable::open(&crate::env::std_env(), &path).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes[index_offset as usize + 4] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert_eq!(open_damage(&path), (index_offset, Damage::Checksum));

        // and an impossible footer is reported at the footer
        let len = bytes.len();
        bytes[len - 8..].copy_from_slice(&u64::MAX.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        assert_eq!(open_damage(&path), (len as u64 - 8, Damage::BadFooter));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn the_smallest_table_opens_and_anything_shorter_is_truncated() {
        let path = temp_path("smallest");
        let mut bytes = record::header(SST_MAGIC_V1, 7).to_vec();
        bytes.extend(index_crc(&[], HEADER_LEN).to_le_bytes());
        bytes.extend(HEADER_LEN.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        let t = SSTable::open(&crate::env::std_env(), &path).unwrap();
        assert_eq!((t.smallest(), t.largest()), (None, None));
        assert_eq!(t.index_memory(), 0);

        // version 2 has a longer footer, so the same length is too short
        for len in [HEADER_LEN + FOOTER_V1, HEADER_LEN + FOOTER - 1] {
            let mut bytes = record::header(SST_MAGIC, 7).to_vec();
            bytes.resize(len as usize, 0);
            fs::write(&path, &bytes).unwrap();
            assert_eq!(open_damage(&path), (0, Damage::Truncated), "{len} bytes");
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_block_closes_only_once_it_is_full() {
        let t = write_numbered("full_blocks", &numbered(1_000));
        assert!(t.index.len() > 10);
        for pair in t.index.windows(2) {
            assert!(pair[1].1 - pair[0].1 >= BLOCK_SIZE, "{pair:?}");
        }
        let keys: usize = t.index.iter().map(|(k, _)| k.len()).sum();
        assert!(t.index_memory() >= keys + t.index.len() * 8);
        fs::remove_file(t.path()).unwrap();
    }

    #[test]
    fn a_run_stops_at_the_record_that_reaches_its_target() {
        let path = temp_path("run_target");
        // 18 bytes each on disk
        let mut rows = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|k| Ok((k, Some("1"))));
        let env = crate::env::std_env();
        let t = SSTable::write_run(&env, &mut rows, &path, 3 * 18).unwrap();
        assert_eq!(t.largest(), Some("c"));
        assert_eq!(rows.next().unwrap().unwrap().0, "d", "left for the next");
        fs::remove_file(path).unwrap();
    }
}
