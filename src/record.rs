use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::env::Env;
use crate::log::log_warn;

// One key/value record, shared by the WAL and the SSTable data section:
// [head_crc][key_len: u32][val_len: u32 or TOMBSTONE][body_crc][key][value]
// head_crc covers the two lengths and body_crc, and is checked before any
// length is trusted: a flipped length bit is the dangerous case, since it
// would desync the parser for every record after. body_crc covers key and
// value. Both crcs also cover the file's random salt (never stored in the record), the same
// trick as SQLite's WAL: a record copied into a user's value, or left over from
// an older file, can't pass the check without knowing that file's salt.

pub const TOMBSTONE: u32 = u32::MAX;

/// A decoded record: key, and value or None for a tombstone.
pub type Entry = (String, Option<String>);
const RECORD_HEAD: u64 = 16;

/// Every WAL and SSTable file starts with [magic: 8][salt: u32][crc32: u32].
/// The crc covers magic and salt: a flipped salt bit would otherwise make
/// every record fail its check, which looks like one big torn tail. The magic
/// says what the file is and which format version wrote it; a file without
/// it was written by an older build (or is not ours), and gets refused
/// untouched instead of misparsed.
/// WAL v1 (one record per fsync): still replayed, never written (#18).
pub const WAL_MAGIC_V1: [u8; 8] = *b"YDBWAL01";
/// WAL v2: every append is one batch frame, see `encode_batch`.
pub const WAL_MAGIC: [u8; 8] = *b"YDBWAL02";
/// SSTables written before bloom filters (#5): still read, never written.
pub const SST_MAGIC_V1: [u8; 8] = *b"YDBSST01";
pub const SST_MAGIC: [u8; 8] = *b"YDBSST02";
pub const HEADER_LEN: u64 = 16;

/// Largest key and value accepted. Writes over the limit are refused, and
/// reads reject bigger lengths before allocating, so a garbage length costs
/// nothing and the torn-tail scan stays fast.
pub const MAX_KEY_LEN: usize = 64 * 1024;
pub const MAX_VALUE_LEN: usize = 4 * 1024 * 1024;
/// Largest batch frame body accepted. Group commit caps a group at about
/// 1 MiB plus one entry, so this is far above anything written, and still
/// small enough that a garbage length costs nothing.
pub const MAX_BATCH_BODY: usize = 16 * 1024 * 1024;

pub fn new_salt(env: &dyn Env) -> u32 {
    let salt = env.next_u64() as u32;
    salt.max(1) // keep 0 out, so tests that encode with salt 0 never collide
}

pub fn header(magic: [u8; 8], salt: u32) -> [u8; HEADER_LEN as usize] {
    let mut h = [0u8; HEADER_LEN as usize];
    h[..8].copy_from_slice(&magic);
    h[8..12].copy_from_slice(&salt.to_le_bytes());
    let crc = crc32(&h[..12]);
    h[12..].copy_from_slice(&crc.to_le_bytes());
    h
}

/// Checks a full header against `magic` and returns its salt.
pub fn parse_header(file: &Path, header: &[u8], magic: [u8; 8]) -> io::Result<u32> {
    parse_header_any(file, header, &[magic]).map(|(_, salt)| salt)
}

/// Like `parse_header`, for a file type with more than one format version.
/// Returns which of `magics` matched, and the salt.
pub fn parse_header_any(
    file: &Path,
    header: &[u8],
    magics: &[[u8; 8]],
) -> io::Result<([u8; 8], u32)> {
    let magic = match header
        .get(..8)
        .and_then(|m| magics.iter().find(|&&x| x == m))
    {
        Some(&m) => m,
        None => return Err(Corruption::error(file, 0, Damage::UnknownFormat)),
    };
    if header.len() < HEADER_LEN as usize {
        return Err(Corruption::error(file, 0, Damage::UnknownFormat));
    }
    if !crc_matches(u32_at(header, 12), crc32(&header[..12])) {
        return Err(Corruption::error(file, 0, Damage::Checksum));
    }
    Ok((magic, u32_at(header, 8)))
}

/// Refuses a write the reader would reject as corrupt.
pub fn check_size(key: &str, value: Option<&str>) -> io::Result<()> {
    if key.len() > MAX_KEY_LEN || value.is_some_and(|v| v.len() > MAX_VALUE_LEN) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("key max {MAX_KEY_LEN} bytes, value max {MAX_VALUE_LEN} bytes"),
        ));
    }
    Ok(())
}

/// What kind of damage was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Damage {
    /// a length points past the end of the region
    Truncated,
    /// a length is over MAX_KEY_LEN / MAX_VALUE_LEN
    BadLength,
    /// the bytes don't match their crc32
    Checksum,
    /// checksum passed but a key or value isn't utf-8
    Utf8,
    /// missing or unknown file header
    UnknownFormat,
    /// sstable footer points outside the file
    BadFooter,
    /// a batch frame passed its checksum but its entries don't add up
    BadBatch,
    /// entries or files don't follow on from each other (raft log, #23)
    BadOrder,
    /// a file that must exist alongside the others is missing
    Missing,
}

/// On-disk corruption, carried inside an `io::Error` of kind `InvalidData`.
/// Get it back with [`Corruption::of`].
#[derive(Debug)]
pub struct Corruption {
    pub file: PathBuf,
    pub offset: u64,
    pub damage: Damage,
    /// what exactly was wrong, when the damage kind alone doesn't say
    pub detail: Option<String>,
}

impl Corruption {
    pub fn error(file: &Path, offset: u64, damage: Damage) -> io::Error {
        Self::build(file, offset, damage, None)
    }

    /// Like [`Corruption::error`], with a sentence on what was wrong.
    pub fn detailed(file: &Path, offset: u64, damage: Damage, detail: String) -> io::Error {
        Self::build(file, offset, damage, Some(detail))
    }

    fn build(file: &Path, offset: u64, damage: Damage, detail: Option<String>) -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            Corruption {
                file: file.to_path_buf(),
                offset,
                damage,
                detail,
            },
        )
    }

    /// The corruption behind `e`, if that is what it is.
    pub fn of(e: &io::Error) -> Option<&Corruption> {
        e.get_ref()?.downcast_ref()
    }
}

impl fmt::Display for Corruption {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let what = match self.damage {
            Damage::Truncated => "length runs past the end",
            Damage::BadLength => "length over the maximum",
            Damage::Checksum => "checksum mismatch",
            Damage::Utf8 => "invalid utf-8",
            Damage::UnknownFormat => {
                "unknown file format (missing YDB header: written by an older youdaheDB?)"
            }
            Damage::BadFooter => "footer points outside the file",
            Damage::BadBatch => "batch entries don't match the batch length",
            Damage::BadOrder => "entries out of order",
            Damage::Missing => "a required file is missing",
        };
        write!(
            f,
            "corrupt {} at offset {}: {what}",
            self.file.display(),
            self.offset
        )?;
        match &self.detail {
            Some(d) => write!(f, " ({d})"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for Corruption {}

// CRC-32 (IEEE), bitwise. Std only, and the WAL is fsync-bound anyway.
pub fn crc32(bytes: &[u8]) -> u32 {
    !crc32_update(!0, bytes)
}

fn crc32_update(crc: u32, bytes: &[u8]) -> u32 {
    bytes.iter().fold(crc, |crc, &b| {
        (0..8).fold(crc ^ b as u32, |c, _| {
            (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())
        })
    })
}

/// Whether a stored checksum matches the computed one. Under `cfg(fuzzing)`
/// (set by cargo-fuzz) every checksum passes, so the fuzzer reaches the
/// parsing behind it: a crafted file can carry valid checksums anyway.
pub(crate) fn crc_matches(stored: u32, computed: u32) -> bool {
    cfg!(fuzzing) || stored == computed
}

pub(crate) fn salted_crc(salt: u32, bytes: &[u8]) -> u32 {
    !crc32_update(crc32_update(!0, &salt.to_le_bytes()), bytes)
}

fn u32_at(buf: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(buf[i..i + 4].try_into().unwrap())
}

pub fn encode(out: &mut Vec<u8>, salt: u32, key: &str, value: Option<&str>) {
    let val_len = value.map_or(TOMBSTONE, |v| v.len() as u32);
    let mut body = key.as_bytes().to_vec();
    body.extend(value.unwrap_or("").as_bytes());

    let mut head = Vec::with_capacity(12);
    head.extend((key.len() as u32).to_le_bytes());
    head.extend(val_len.to_le_bytes());
    head.extend(salted_crc(salt, &body).to_le_bytes());

    out.extend(salted_crc(salt, &head).to_le_bytes());
    out.extend(head);
    out.extend(body);
}

// Reads the record starting at `offset`, which must end by `end`. Any damage is
// a Corruption error naming the file and offset; returns the entry and its encoded size.
pub fn read(
    r: &mut impl Read,
    file: &Path,
    salt: u32,
    offset: u64,
    end: u64,
) -> io::Result<(String, Option<String>, u64)> {
    let corrupt = |damage| Corruption::error(file, offset, damage);
    // bounding every length by `end` means a garbage length can't make us
    // allocate gigabytes or read into the next region
    let avail = end.saturating_sub(offset);
    if avail < RECORD_HEAD {
        return Err(corrupt(Damage::Truncated));
    }
    let mut head = [0u8; RECORD_HEAD as usize];
    r.read_exact(&mut head)?;
    // the lengths are trusted only after their own crc passes, so garbage at
    // any offset is rejected after 16 bytes: the torn-tail scan stays linear
    if !crc_matches(u32_at(&head, 0), salted_crc(salt, &head[4..])) {
        return Err(corrupt(Damage::Checksum));
    }
    let key_len = u32_at(&head, 4) as usize;
    let val_len = u32_at(&head, 8);
    let value_len = if val_len == TOMBSTONE {
        0
    } else {
        val_len as usize
    };
    if key_len > MAX_KEY_LEN || value_len > MAX_VALUE_LEN {
        return Err(corrupt(Damage::BadLength));
    }
    let size = RECORD_HEAD + (key_len + value_len) as u64;
    if size > avail {
        return Err(corrupt(Damage::Truncated));
    }
    let mut body = vec![0u8; key_len + value_len];
    r.read_exact(&mut body)?;
    if !crc_matches(u32_at(&head, 12), salted_crc(salt, &body)) {
        return Err(corrupt(Damage::Checksum));
    }

    let utf8 = |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|_| corrupt(Damage::Utf8));
    let key = utf8(&body[..key_len])?;
    let value = match val_len {
        TOMBSTONE => None,
        _ => Some(utf8(&body[key_len..])?),
    };
    Ok((key, value, size))
}

/// Reads every record of an append-only log from `start` to `len`. Returns them,
/// plus the offset to truncate at when the log ends in a torn tail.
///
/// A crash can only tear the LAST record, so damage with nothing intact after
/// it is a torn tail; damage with intact records after it is corruption with
/// acked data behind it, and is an error. Accepted risk: bit rot in the last
/// acked record looks exactly like a torn tail. Postgres makes the same call.
pub fn read_log(
    env: &dyn Env,
    file: &mut (impl Read + io::Seek),
    path: &Path,
    salt: u32,
    start: u64,
    len: u64,
) -> io::Result<(Vec<Entry>, Option<u64>)> {
    read_log_with(env, file, path, salt, start, len, read_one)
}

/// Reads one unit of a log (a record or a batch frame) starting at `offset`
/// and ending by `end`: its entries and its encoded size.
pub type ReadUnit = fn(&mut dyn Read, &Path, u32, u64, u64) -> io::Result<(Vec<Entry>, u64)>;

/// `ReadUnit` for a log of plain records (v1 WAL, manifest).
pub fn read_one(
    r: &mut dyn Read,
    file: &Path,
    salt: u32,
    offset: u64,
    end: u64,
) -> io::Result<(Vec<Entry>, u64)> {
    let (key, value, size) = read(&mut &mut *r, file, salt, offset, end)?;
    Ok((vec![(key, value)], size))
}

/// `read_log` for a log whose units are read by `unit`; the torn-tail rule is
/// the same, applied to whole units.
pub fn read_log_with(
    env: &dyn Env,
    file: &mut (impl Read + io::Seek),
    path: &Path,
    salt: u32,
    start: u64,
    len: u64,
    unit: ReadUnit,
) -> io::Result<(Vec<Entry>, Option<u64>)> {
    use std::io::{BufReader, Seek, SeekFrom};
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file);
    let mut entries = Vec::new();
    let mut pos = start;
    while pos < len {
        match unit(&mut reader, path, salt, pos, len) {
            Ok((unit_entries, size)) => {
                entries.extend(unit_entries);
                pos += size;
            }
            Err(e) if is_torn_damage(&e) => {
                let mut rest = Vec::new();
                // past the buffer: re-seek the file itself
                let f = reader.get_mut();
                f.seek(SeekFrom::Start(pos))?;
                f.read_to_end(&mut rest)?;
                if intact_unit_after(&rest, salt, unit).is_some() {
                    return Err(e);
                }
                log_warn!(env, "{e}, discarding the torn last {} bytes", len - pos);
                return Ok((entries, Some(pos)));
            }
            Err(e) => return Err(e),
        }
    }
    Ok((entries, None))
}

/// Appends one batch frame holding every entry, under one checksum (#18):
/// [head_crc][count: u32][body_len: u32][body_crc][body]
/// body = per entry [key_len: u32][val_len: u32 or TOMBSTONE][key][value].
/// Same 16-byte head as a record, salted the same way. A group of writes is
/// one frame so a crash mid-fsync tears at most the last frame, dropping the
/// whole unacked group, never leaving a hole with intact records behind it.
pub fn encode_batch(out: &mut Vec<u8>, salt: u32, entries: &[(&str, Option<&str>)]) {
    // body written straight after a 16-byte placeholder head, then the head
    // is filled in: no second copy of a frame that can be 16 MiB
    let start = out.len();
    out.extend([0u8; RECORD_HEAD as usize]);
    for &(key, value) in entries {
        out.extend((key.len() as u32).to_le_bytes());
        out.extend(value.map_or(TOMBSTONE, |v| v.len() as u32).to_le_bytes());
        out.extend(key.as_bytes());
        out.extend(value.unwrap_or("").as_bytes());
    }
    let body_start = start + RECORD_HEAD as usize;
    let body_len = (out.len() - body_start) as u32;
    let body_crc = salted_crc(salt, &out[body_start..]);
    let mut head = [0u8; 12];
    head[..4].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    head[4..8].copy_from_slice(&body_len.to_le_bytes());
    head[8..].copy_from_slice(&body_crc.to_le_bytes());
    out[start..start + 4].copy_from_slice(&salted_crc(salt, &head).to_le_bytes());
    out[start + 4..body_start].copy_from_slice(&head);
}

/// Reads the batch frame at `offset`, see `encode_batch`.
pub fn read_batch(
    r: &mut dyn Read,
    file: &Path,
    salt: u32,
    offset: u64,
    end: u64,
) -> io::Result<(Vec<Entry>, u64)> {
    let corrupt = |damage| Corruption::error(file, offset, damage);
    let avail = end.saturating_sub(offset);
    if avail < RECORD_HEAD {
        return Err(corrupt(Damage::Truncated));
    }
    let mut head = [0u8; RECORD_HEAD as usize];
    r.read_exact(&mut head)?;
    if !crc_matches(u32_at(&head, 0), salted_crc(salt, &head[4..])) {
        return Err(corrupt(Damage::Checksum));
    }
    let count = u32_at(&head, 4) as usize;
    let body_len = u32_at(&head, 8) as usize;
    // the head passed its checksum, so impossible lengths were written that
    // way: corruption, never a torn tail to cut off (every entry is at least
    // 8 bytes of lengths)
    if count == 0 || body_len > MAX_BATCH_BODY || count > body_len / 8 {
        return Err(corrupt(Damage::BadBatch));
    }
    let size = RECORD_HEAD + body_len as u64;
    if size > avail {
        return Err(corrupt(Damage::Truncated));
    }
    let mut body = vec![0u8; body_len];
    r.read_exact(&mut body)?;
    if !crc_matches(u32_at(&head, 12), salted_crc(salt, &body)) {
        return Err(corrupt(Damage::Checksum));
    }

    // the checksum passed, so anything wrong from here on was written that
    // way: not a torn tail, never silently dropped
    let bad = || corrupt(Damage::BadBatch);
    let utf8 = |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|_| corrupt(Damage::Utf8));
    // count is bounded only by body_len / 8: clamp what a crafted frame reserves
    let mut entries = Vec::with_capacity(count.min(4096));
    let mut i = 0;
    for _ in 0..count {
        if body.len() - i < 8 {
            return Err(bad());
        }
        let key_len = u32_at(&body, i) as usize;
        let val_len = u32_at(&body, i + 4);
        let value_len = if val_len == TOMBSTONE {
            0
        } else {
            val_len as usize
        };
        i += 8;
        if key_len > MAX_KEY_LEN
            || value_len > MAX_VALUE_LEN
            || body.len() - i < key_len + value_len
        {
            return Err(bad());
        }
        let key = utf8(&body[i..i + key_len])?;
        let value = match val_len {
            TOMBSTONE => None,
            _ => Some(utf8(&body[i + key_len..i + key_len + value_len])?),
        };
        i += key_len + value_len;
        entries.push((key, value));
    }
    if i != body.len() {
        return Err(bad());
    }
    Ok((entries, size))
}

// damage a crash mid-append can produce; utf-8 errors and bad headers can't
fn is_torn_damage(e: &io::Error) -> bool {
    matches!(
        Corruption::of(e).map(|c| c.damage),
        Some(Damage::Truncated | Damage::BadLength | Damage::Checksum)
    )
}

/// Offset (relative to `bytes`) of the first intact record found after byte 0,
/// if any. Used to tell a torn tail, where nothing valid follows the damage,
/// from corruption in the middle, where acked records do.
#[cfg(test)]
pub fn intact_record_after(bytes: &[u8], salt: u32) -> Option<usize> {
    intact_unit_after(bytes, salt, read_one)
}

fn intact_unit_after(bytes: &[u8], salt: u32, unit: ReadUnit) -> Option<usize> {
    let end = bytes.len() as u64;
    (1..bytes.len()).find(|&i| unit(&mut &bytes[i..], Path::new(""), salt, i as u64, end).is_ok())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;

    #[test]
    fn test_crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn test_any_flipped_byte_is_rejected() {
        let mut rec = Vec::new();
        encode(&mut rec, 7, "key", Some("value"));
        let end = rec.len() as u64;
        assert!(read(&mut &rec[..], Path::new("t"), 7, 0, end).is_ok());

        for i in 0..rec.len() {
            let mut bad = rec.clone();
            bad[i] ^= 0x01;
            let err = read(&mut &bad[..], Path::new("t"), 7, 0, end).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "byte {i}");
            assert_eq!(Corruption::of(&err).unwrap().offset, 0, "byte {i}");
        }
    }

    #[test]
    fn test_intact_record_after_finds_the_next_good_record() {
        let mut bytes = Vec::new();
        encode(&mut bytes, 7, "a", Some("1"));
        let second = bytes.len();
        encode(&mut bytes, 7, "b", Some("2"));
        bytes[2] ^= 0xFF;
        assert_eq!(intact_record_after(&bytes, 7), Some(second));
        assert_eq!(intact_record_after(&bytes, 8), None, "other salt");
        assert_eq!(intact_record_after(&bytes[second..second + 5], 7), None);
    }

    #[test]
    fn test_garbage_lengths_are_rejected_before_allocating() {
        // garbage head: rejected by its crc after 16 bytes
        let rec = [0x22u8, 0, 0, 0].repeat(4);
        let err = read(&mut &rec[..], Path::new("t"), 7, 0, u64::MAX).unwrap_err();
        assert_eq!(Corruption::of(&err).unwrap().damage, Damage::Checksum);
        // a head with a valid crc but a 4 GiB key_len: rejected before allocating
        let mut head = Vec::new();
        head.extend(u32::MAX.to_le_bytes());
        head.extend(0u32.to_le_bytes());
        head.extend(0u32.to_le_bytes());
        let mut rec = salted_crc(7, &head).to_le_bytes().to_vec();
        rec.extend(head);
        let err = read(&mut &rec[..], Path::new("t"), 7, 0, u64::MAX).unwrap_err();
        assert_eq!(Corruption::of(&err).unwrap().damage, Damage::BadLength);
        assert!(check_size(&"k".repeat(MAX_KEY_LEN + 1), None).is_err());
        assert!(check_size("k", Some(&"v".repeat(MAX_VALUE_LEN + 1))).is_err());
        assert!(check_size("k", Some("v")).is_ok());
    }

    fn damage<T: fmt::Debug>(r: io::Result<T>) -> Damage {
        Corruption::of(&r.unwrap_err()).unwrap().damage
    }

    // the exact bytes on disk, worked out outside this code (zlib's crc32):
    // a checksum that changed the same way for reads and writes would pass
    // every round trip and still make existing files unreadable
    #[test]
    fn a_record_keeps_its_bytes_on_disk() {
        let mut rec = Vec::new();
        encode(&mut rec, 7, "key", Some("value"));
        #[rustfmt::skip]
        let want = [0x02, 0x07, 0xf6, 0xb5, 0x03, 0x00, 0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x6f, 0x03, 0x3a, 0xac, 0x6b, 0x65, 0x79, 0x76, 0x61, 0x6c, 0x75, 0x65];
        assert_eq!(rec, want);
    }

    #[test]
    fn a_header_cut_short_is_refused() {
        let h = header(SST_MAGIC, 7);
        assert_eq!(
            damage(parse_header(Path::new("t"), &h[..10], SST_MAGIC)),
            Damage::UnknownFormat
        );
        assert_eq!(parse_header(Path::new("t"), &h, SST_MAGIC).unwrap(), 7);
    }

    fn read_whole(rec: &[u8]) -> io::Result<(String, Option<String>, u64)> {
        read(&mut &rec[..], Path::new("t"), 7, 0, rec.len() as u64)
    }

    #[test]
    fn records_at_the_size_limits_read_and_one_byte_past_is_refused() {
        let key = |n| "k".repeat(n);
        let value = |n| "v".repeat(n);
        for (k, v) in [
            (String::new(), None), // nothing but a head
            (key(MAX_KEY_LEN), None),
            ("k".into(), Some(value(MAX_VALUE_LEN))),
        ] {
            let mut rec = Vec::new();
            encode(&mut rec, 7, &k, v.as_deref());
            let size = rec.len() as u64;
            assert!(read_whole(&rec).unwrap() == (k, v, size), "{size} bytes");
        }
        for (k, v) in [
            (key(MAX_KEY_LEN + 1), None),
            ("k".into(), Some(value(MAX_VALUE_LEN + 1))),
        ] {
            let mut rec = Vec::new();
            encode(&mut rec, 7, &k, v.as_deref());
            assert_eq!(damage(read_whole(&rec).map(|_| ())), Damage::BadLength);
        }
    }

    // a batch frame with valid checksums around whatever it is given
    fn frame(count: u32, body_len: u32, body: &[u8]) -> Vec<u8> {
        let mut head = count.to_le_bytes().to_vec();
        head.extend(body_len.to_le_bytes());
        head.extend(salted_crc(7, body).to_le_bytes());
        let mut out = salted_crc(7, &head).to_le_bytes().to_vec();
        out.extend(head);
        out.extend(body);
        out
    }

    fn read_frame(bytes: &[u8]) -> io::Result<(Vec<Entry>, u64)> {
        read_batch(&mut &bytes[..], Path::new("t"), 7, 0, bytes.len() as u64)
    }

    // Truncated is cut off as a torn write; BadBatch refuses to open. A head
    // that no writer could have produced must never be the first kind, even
    // when the body is missing too.
    #[test]
    fn an_impossible_batch_head_is_never_taken_for_a_torn_write() {
        let max = MAX_BATCH_BODY as u32;
        for (count, body_len) in [(0, 0), (1, max + 1), (2, 8)] {
            assert_eq!(
                damage(read_frame(&frame(count, body_len, b""))),
                Damage::BadBatch,
                "count {count}, body {body_len}"
            );
        }
        for (count, body_len) in [(1, 8), (1, max), (max / 8, max)] {
            assert_eq!(
                damage(read_frame(&frame(count, body_len, b""))),
                Damage::Truncated,
                "count {count}, body {body_len}"
            );
        }
    }

    #[test]
    fn batch_entries_at_the_size_limits_read_and_anything_past_is_refused() {
        let key = "k".repeat(MAX_KEY_LEN);
        let value = "v".repeat(MAX_VALUE_LEN);
        // the last entry is its two lengths and nothing else
        let entries = [(&*key, None), ("k", Some(&*value)), ("", None)];
        let mut bytes = Vec::new();
        encode_batch(&mut bytes, 7, &entries);
        let (read, size) = read_frame(&bytes).unwrap();
        assert_eq!(size, bytes.len() as u64);
        assert!(read
            .iter()
            .map(|(k, v)| (&**k, v.as_deref()))
            .eq(entries.iter().copied()));

        let (key, value) = (key + "k", value + "v");
        for entry in [(&*key, None), ("k", Some(&*value))] {
            let mut bytes = Vec::new();
            encode_batch(&mut bytes, 7, &[entry]);
            assert_eq!(damage(read_frame(&bytes).map(|_| ())), Damage::BadBatch);
        }

        let entry = |key_len: u32, value_len: u32, bytes: &[u8]| {
            let mut e = key_len.to_le_bytes().to_vec();
            e.extend(value_len.to_le_bytes());
            e.extend(bytes);
            e
        };
        // lengths running past the body, and a second entry with no room left
        for (count, body) in [
            (1, entry(5, 0, b"abc")),
            (1, entry(1, 5, b"abc")),
            (2, entry(5, 0, b"abcdefgh")),
        ] {
            let bytes = frame(count, body.len() as u32, &body);
            assert_eq!(damage(read_frame(&bytes)), Damage::BadBatch, "{body:?}");
        }
    }

    // a crash can't write a valid checksum over bad text, so this is damage
    // even in the last place, where a torn write would be cut off
    #[test]
    fn a_bad_last_record_with_a_valid_checksum_refuses_the_log() {
        let mut log = Vec::new();
        encode(&mut log, 7, "good", Some("1"));
        let start = log.len();
        encode(&mut log, 7, "k", Some("v"));
        log[start + 16] = 0xFF; // not utf-8
        let body_crc = salted_crc(7, &log[start + 16..]).to_le_bytes();
        log[start + 12..start + 16].copy_from_slice(&body_crc);
        let head_crc = salted_crc(7, &log[start + 4..start + 16]).to_le_bytes();
        log[start..start + 4].copy_from_slice(&head_crc);
        let env = crate::env::std_env();
        let len = log.len() as u64;
        let mut file = io::Cursor::new(&log);
        assert_eq!(
            damage(read_log(&*env, &mut file, Path::new("t"), 7, 0, len)),
            Damage::Utf8
        );
    }
}
