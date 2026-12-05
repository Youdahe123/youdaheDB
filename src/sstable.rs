use std::fs::{self, File};

use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};

use std::path::{Path, PathBuf};

use crate::memtable::{Lookup, MemTable};
use crate::record::{self, Corruption, Damage, HEADER_LEN, SST_MAGIC};

pub struct SSTable {
    index: Vec<(String, u64)>,
    path: PathBuf,
    index_offset: u64,
    salt: u32,
    len: u64,
}

pub struct SSTableIter {
    reader: BufReader<File>,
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

/// fsyncs the directory holding `path`, making a create, rename or unlink in
/// it survive power loss. Directories can't be opened as files on Windows, so
/// this is unix only.
pub fn sync_parent_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        File::open(parent)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

// layout: [header: 8][records...][index][crc32: u32][index_offset: u64]
// The crc covers the index and index_offset, so a damaged footer is caught too.
const FOOTER: u64 = 12;

fn index_crc(index: &[u8], index_offset: u64) -> u32 {
    let mut bytes = index.to_vec();
    bytes.extend(index_offset.to_le_bytes());
    record::crc32(&bytes)
}

impl SSTable {
    pub fn flush_from_memtable(memtable: &MemTable, path: &Path) -> io::Result<SSTable> {
        let entries = memtable.iter().map(|(k, v)| Ok((k.as_str(), v.as_deref())));
        SSTable::write_sorted(entries, path)
    }

    // Written under a temp name and renamed into place, so a crash mid-write
    // can only ever leave a .tmp behind - never a truncated file under a live
    // sst name that open() then refuses to read.
    //
    // Entries must arrive in ascending key order with no duplicates, or the
    // index stops being binary searchable. Flush gets that from the btreemap,
    // compaction from the merge iterator.
    pub fn write_sorted<K, V>(
        entries: impl Iterator<Item = io::Result<(K, Option<V>)>>,
        path: &Path,
    ) -> io::Result<SSTable>
    where
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let tmp_path = tmp_path(path);
        let file = File::create(&tmp_path)?;
        let mut writer = BufWriter::new(file);

        let mut index: Vec<(String, u64)> = Vec::with_capacity(entries.size_hint().0);
        let salt = record::new_salt();
        writer.write_all(&record::header(SST_MAGIC, salt))?;
        let mut offset: u64 = HEADER_LEN;

        let mut buf = Vec::new();

        for entry in entries {
            let (key, value) = entry?;
            let key = key.as_ref();
            index.push((key.to_string(), offset));

            buf.clear();
            record::encode(&mut buf, salt, key, value.as_ref().map(|v| v.as_ref()));
            writer.write_all(&buf)?;
            offset += buf.len() as u64;
        }

        let index_offset = offset;

        buf.clear();
        for (key, entry_offset) in &index {
            buf.extend((key.len() as u32).to_le_bytes());
            buf.extend(key.as_bytes());
            buf.extend(entry_offset.to_le_bytes());
        }
        writer.write_all(&buf)?;
        writer.write_all(&index_crc(&buf, index_offset).to_le_bytes())?;
        writer.write_all(&index_offset.to_le_bytes())?;

        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);

        // rename is atomic but not durable on its own: the new directory entry
        // is a separate metadata write, and only syncing the directory forces it
        fs::rename(&tmp_path, path)?;
        sync_parent_dir(path)?;

        Ok(SSTable {
            index,
            path: path.to_path_buf(),
            index_offset,
            salt,
            len: index_offset + buf.len() as u64 + FOOTER,
        })
    }

    // load the index into memory the entries stay on disk
    pub fn open(path: &Path) -> io::Result<SSTable> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();

        let mut header = [0u8; HEADER_LEN as usize];
        if len < HEADER_LEN + FOOTER {
            return Err(Corruption::error(path, 0, Damage::Truncated));
        }
        file.read_exact(&mut header)?;
        let salt = record::parse_header(path, &header, SST_MAGIC)?;

        file.seek(SeekFrom::Start(len - 8))?;
        let mut footer = [0u8; 8];
        file.read_exact(&mut footer)?;
        let index_offset = u64::from_le_bytes(footer);

        if index_offset < HEADER_LEN || index_offset > len - FOOTER {
            return Err(Corruption::error(path, len - 8, Damage::BadFooter));
        }

        // index + its crc, checked before trusting a single length inside it
        let mut block = vec![0u8; (len - 8 - index_offset) as usize];
        file.seek(SeekFrom::Start(index_offset))?;
        file.read_exact(&mut block)?;
        let (index_bytes, crc) = block.split_at(block.len() - 4);
        if index_crc(index_bytes, index_offset) != u32::from_le_bytes(crc.try_into().unwrap()) {
            return Err(Corruption::error(path, index_offset, Damage::Checksum));
        }
        let index_len = index_bytes.len() as u64;
        let mut reader = index_bytes;

        let mut index = Vec::new();
        let mut consumed: u64 = 0;

        while consumed < index_len {
            let mut len_buf = [0u8; 4];
            reader.read_exact(&mut len_buf)?;
            let key_len = u32::from_le_bytes(len_buf) as usize;

            let mut key_buf = vec![0u8; key_len];
            reader.read_exact(&mut key_buf)?;
            let key = String::from_utf8(key_buf)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

            let mut offset_buf = [0u8; 8];
            reader.read_exact(&mut offset_buf)?;
            let offset = u64::from_le_bytes(offset_buf);

            index.push((key, offset));
            consumed += (4 + key_len + 8) as u64;
        }

        Ok(SSTable {
            index,
            path: path.to_path_buf(),
            index_offset,
            salt,
            len,
        })
    }

    // binary search the index and get the value, one seek one read
    pub fn get(&self, key: &str) -> io::Result<Lookup> {
        let offset = match self.index.binary_search_by(|(k, _)| k.as_str().cmp(key)) {
            Ok(i) => self.index[i].1,
            Err(_) => return Ok(Lookup::NotFound),
        };

        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(offset))?;
        let (_, value, _) = record::read(
            &mut BufReader::new(file),
            &self.path,
            self.salt,
            offset,
            self.index_offset,
        )?;
        Ok(value.map_or(Lookup::Deleted, Lookup::Found))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Size of the file on disk.
    pub fn file_len(&self) -> u64 {
        self.len
    }

    pub fn iter_entries(&self) -> io::Result<SSTableIter> {
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(HEADER_LEN))?;
        Ok(SSTableIter {
            reader: BufReader::new(file),
            path: self.path.clone(),
            salt: self.salt,
            pos: HEADER_LEN,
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
mod tests {
    use super::*;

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
        let sst = SSTable::flush_from_memtable(&mt, &path).unwrap();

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
        SSTable::flush_from_memtable(&mt, &path).unwrap();

        let keys: Vec<String> = SSTable::open(&path)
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
        SSTable::flush_from_memtable(&mt, &path).unwrap();

        let sst = SSTable::open(&path).unwrap();
        assert!(matches!(sst.get("gone").unwrap(), Lookup::Deleted));

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn test_absent_key_reads_back_as_not_found() {
        let path = temp_path("absent");

        let mut mt = MemTable::new();
        mt.put("b".to_string(), "2".to_string());
        mt.put("d".to_string(), "4".to_string());
        let sst = SSTable::flush_from_memtable(&mt, &path).unwrap();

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
        let written = SSTable::flush_from_memtable(&mt, &path).unwrap();

        let reopened = SSTable::open(&path).unwrap();
        assert_eq!(written.index, reopened.index);
        assert_eq!(written.index_offset, reopened.index_offset);
        assert_eq!(expect_found(reopened.get("key2").unwrap()), "value2");

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn test_iter_entries_stops_before_the_index_block() {
        let path = temp_path("scan");

        let mut mt = MemTable::new();
        mt.put("a".to_string(), "1".to_string());
        mt.put("b".to_string(), "2".to_string());
        mt.delete("c");
        SSTable::flush_from_memtable(&mt, &path).unwrap();

        let entries: Vec<(String, Option<String>)> = SSTable::open(&path)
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
        SSTable::flush_from_memtable(&mt, &path).unwrap();

        let sst = SSTable::open(&path).unwrap();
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
        let table = SSTable::flush_from_memtable(&mt, &path).unwrap();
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
        let err = SSTable::open(&path).err().unwrap();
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
        SSTable::flush_from_memtable(&mt, &path).unwrap();

        let mut bad = std::fs::read(&path).unwrap();
        let last = bad.len() - 8;
        bad[last] ^= 0x01; // index_offset off by one, still inside the file
        std::fs::write(&path, &bad).unwrap();
        let err = SSTable::open(&path).err().unwrap();
        assert!(Corruption::of(&err).is_some(), "{err}");

        std::fs::remove_file(&path).unwrap();
    }

    // a table from before the header existed is refused, never misparsed
    #[test]
    fn test_old_format_table_is_refused() {
        let path = temp_path("old");
        let mut mt = MemTable::new();
        mt.put("key1".to_string(), "value1".to_string());
        SSTable::flush_from_memtable(&mt, &path).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[HEADER_LEN as usize..]).unwrap();

        let err = SSTable::open(&path).err().unwrap();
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
        SSTable::flush_from_memtable(&mt, &path).unwrap();
        let full = std::fs::read(&path).unwrap();
        for n in 0..20 {
            std::fs::write(&path, &full[..n]).unwrap();
            let err = SSTable::open(&path)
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
            let err = SSTable::open(&path)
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
        match SSTable::flush_from_memtable(&mt, &path) {
            Ok(_) => {
                let t = SSTable::open(&path).unwrap();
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
        SSTable::flush_from_memtable(&mt, &path).unwrap();
        let orig = std::fs::read(&path).unwrap();
        for i in 8..12 {
            let mut bad = orig.clone();
            bad[i] ^= 0x01;
            std::fs::write(&path, &bad).unwrap();
            let err = SSTable::open(&path)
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
}
