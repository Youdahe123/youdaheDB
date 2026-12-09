//! A bloom filter per SSTable (#5): "definitely not here" or "maybe here",
//! never a false negative.
//!
//! The hash is part of the on-disk format. A filter is written by one
//! process and read by every later one, so it must hash the same way forever:
//! std's `RandomState` is seeded per process and would make a reloaded
//! filter reject keys it holds, a silent lost read. This is FNV-1a with a
//! splitmix64 finish, both fixed functions; `known_bits_never_change` pins
//! the output.

use std::io;

/// About a 1% false-positive rate at 7 probes.
pub const BITS_PER_KEY: usize = 10;

/// First byte of a serialized filter: which kind of filter follows, so a later
/// one (a prefix filter, a different hash) is a new kind, not a new table
/// format. 1 = whole-key filter, this hash, double hashing.
const KIND_WHOLE_KEY: u8 = 1;

/// The most probes a filter may claim; anything above is a damaged filter.
const MAX_PROBES: u8 = 30;

pub struct BloomFilter {
    bits: Vec<u8>,
    probes: u8,
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn splitmix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// The 64-bit hash every probe position is derived from.
pub fn key_hash(key: &str) -> u64 {
    splitmix64(fnv1a(key.as_bytes()))
}

impl BloomFilter {
    pub fn new(expected_items: usize, bits_per_item: usize) -> BloomFilter {
        // at least 64 bits, so a tiny table still gets a useful filter
        let bits = (expected_items * bits_per_item).max(64);
        // k = bits_per_item * ln 2 minimises false positives
        let probes =
            ((bits_per_item as f64 * std::f64::consts::LN_2).round() as u8).clamp(1, MAX_PROBES);
        BloomFilter {
            bits: vec![0; bits.div_ceil(8)],
            probes,
        }
    }

    // Double hashing (Kirsch-Mitzenmacher): probe i lands on h1 + i*h2. h2 is
    // odd so the probes don't collapse onto one bit when h2 shares a factor
    // with the bit count.
    fn positions(&self, h1: u64) -> impl Iterator<Item = usize> {
        let h2 = splitmix64(h1) | 1;
        let m = (self.bits.len() * 8) as u64;
        (0..self.probes as u64).map(move |i| (h1.wrapping_add(i.wrapping_mul(h2)) % m) as usize)
    }

    #[cfg(test)]
    pub fn insert(&mut self, key: &str) {
        self.insert_hash(key_hash(key));
    }

    /// Inserts a key by its `key_hash`, so a writer can collect 8 bytes per
    /// key and size the filter once it knows the count.
    pub fn insert_hash(&mut self, h1: u64) {
        for p in self.positions(h1).collect::<Vec<_>>() {
            self.bits[p / 8] |= 1 << (p % 8);
        }
    }

    pub fn may_contain(&self, key: &str) -> bool {
        self.positions(key_hash(key))
            .all(|p| self.bits[p / 8] & (1 << (p % 8)) != 0)
    }

    /// `[kind: u8][probes: u8][bits...]`
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(2 + self.bits.len());
        out.push(KIND_WHOLE_KEY);
        out.push(self.probes);
        out.extend(&self.bits);
        out
    }

    /// The caller has already checked the bytes' crc; this only refuses a
    /// shape no writer produces.
    pub fn from_bytes(bytes: &[u8]) -> io::Result<BloomFilter> {
        match bytes {
            [KIND_WHOLE_KEY, probes, bits @ ..]
                if (1..=MAX_PROBES).contains(probes) && !bits.is_empty() =>
            {
                let probes = *probes;
                Ok(BloomFilter {
                    bits: bits.to_vec(),
                    probes,
                })
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed bloom filter",
            )),
        }
    }
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests {
    use super::*;

    fn filter_of(n: usize) -> BloomFilter {
        let mut f = BloomFilter::new(n, BITS_PER_KEY);
        for i in 0..n {
            f.insert(&format!("key{i}"));
        }
        f
    }

    // the one property that must hold absolutely
    #[test]
    fn inserted_keys_are_never_rejected() {
        let f = filter_of(10_000);
        for i in 0..10_000 {
            assert!(
                f.may_contain(&format!("key{i}")),
                "false negative on key{i}"
            );
        }
    }

    #[test]
    fn absent_keys_are_mostly_rejected() {
        let f = filter_of(10_000);
        let hits = (0..100_000)
            .filter(|i| f.may_contain(&format!("absent{i}")))
            .count();
        let rate = hits as f64 / 100_000.0;
        assert!(
            rate < 0.02,
            "false-positive rate {rate}, expected about 0.01"
        );
    }

    #[test]
    fn bytes_round_trip_and_keep_both_properties() {
        let f = filter_of(1000);
        let g = BloomFilter::from_bytes(&f.to_bytes()).unwrap();
        assert_eq!(g.to_bytes(), f.to_bytes());
        assert!((0..1000).all(|i| g.may_contain(&format!("key{i}"))));
        assert!(
            (0..1000)
                .filter(|i| g.may_contain(&format!("absent{i}")))
                .count()
                < 50
        );
    }

    #[test]
    fn malformed_bytes_are_refused() {
        for bad in [
            &[][..],
            &[1, 7][..],
            &[1, 0, 1, 2][..],
            &[1, 31, 1, 2][..],
            &[2, 7, 1, 2][..], // an unknown kind
        ] {
            assert!(BloomFilter::from_bytes(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn empty_table_rejects_everything() {
        let f = BloomFilter::new(0, BITS_PER_KEY);
        assert!(!f.may_contain(""));
        assert!(!f.may_contain("k"));
    }

    // Stands in for "written by one process, read by another": these values
    // were produced once and must come out the same in every process, on
    // every platform, forever. A per-process seeded hash fails this on the
    // first run; changing the hash breaks every filter already on disk.
    #[test]
    fn known_bits_never_change() {
        assert_eq!(fnv1a(b"hello"), 0xa430_d846_80aa_bd0b);
        let mut f = BloomFilter::new(4, BITS_PER_KEY);
        for k in ["apple", "banana", "cherry", "user:42"] {
            f.insert(k);
        }
        assert_eq!(
            crate::record::crc32(&f.to_bytes()),
            KNOWN_CRC,
            "bloom hashing changed: filters on disk would reject keys they hold"
        );
    }

    const KNOWN_CRC: u32 = 1_574_630_518;
}
