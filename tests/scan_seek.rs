//! Range and prefix scans seek each table to their start and skip tables
//! outside their bounds, so a paged scan (the server's SCAN, #19) costs the
//! keys of its page rather than every key before it.
//!
//! "Did not read" is shown by damage: a block or table the scan must skip is
//! corrupted, and the scan still succeeds, while a full scan fails on it.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use youdaheDB::env::{Env, EnvFile, EnvLock, EnvRef, EnvThread, MemEnv, ThreadBody};
use youdaheDB::log::Logger;
use youdaheDB::{Engine, Scan};

const DIR: &str = "/db";

fn open(mem: &Arc<MemEnv>) -> Engine {
    let env: EnvRef = mem.clone();
    Engine::open_with_env(&env, DIR).unwrap()
}

fn tables(mem: &MemEnv) -> Vec<PathBuf> {
    mem.image()
        .into_keys()
        .filter(|p| p.extension().is_some_and(|e| e == "sst"))
        .collect()
}

fn rows(scan: Scan<'_>) -> std::io::Result<Vec<(String, String)>> {
    scan.iter()?.collect()
}

// flips one byte a quarter of the way into the file: a data block in the
// middle of the table (open checks the first one)
fn damage_a_middle_block(mem: &MemEnv, path: &Path) {
    let mut bytes = mem.read_all(path).unwrap();
    let at = bytes.len() / 4;
    bytes[at] ^= 0xFF;
    mem.write_all(path, &bytes).unwrap();
}

#[test]
fn a_range_scan_starting_late_in_a_table_skips_its_earlier_blocks() {
    let mem = Arc::new(MemEnv::new(1));
    let db = open(&mem);
    // ~100 bytes a record, so ~40 records a 4 KiB block and dozens of blocks
    for i in 0..2_000 {
        db.put(&format!("k{i:05}"), &"v".repeat(80)).unwrap();
    }
    db.flush().unwrap();
    drop(db);
    let [sst] = tables(&mem).try_into().unwrap();
    damage_a_middle_block(&mem, &sst);

    let db = open(&mem);
    assert!(
        rows(db.scan().unwrap()).is_err(),
        "a full scan reads the damage"
    );
    // the damage sits about a quarter in, around k00400; start well past it
    let page = rows(db.scan_range(Some("k01500"), Some("k01510")).unwrap()).unwrap();
    assert_eq!(page.len(), 10);
    assert_eq!(page[0].0, "k01500");
    let prefix = rows(db.scan_prefix("k019").unwrap()).unwrap();
    assert_eq!(prefix.len(), 100);
}

// MemEnv, counting how often each table file is opened for reading
struct CountingEnv {
    mem: Arc<MemEnv>,
    opens: Mutex<BTreeMap<PathBuf, usize>>,
}

impl CountingEnv {
    fn opened(&self) -> BTreeMap<PathBuf, usize> {
        std::mem::take(&mut *self.opens.lock().unwrap())
    }
}

impl Env for CountingEnv {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        if path.extension().is_some_and(|e| e == "sst") {
            *self
                .opens
                .lock()
                .unwrap()
                .entry(path.to_path_buf())
                .or_default() += 1;
        }
        self.mem.open_read(path)
    }
    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.mem.open_rw(path)
    }
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.mem.open_append(path)
    }
    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.mem.create_truncate(path)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.mem.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.mem.remove_file(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.mem.read_dir(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.mem.create_dir_all(path)
    }
    fn exists(&self, path: &Path) -> bool {
        self.mem.exists(path)
    }
    fn is_plain_file(&self, path: &Path) -> io::Result<bool> {
        self.mem.is_plain_file(path)
    }
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.mem.real_path(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.mem.sync_dir(path)
    }
    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.mem.lock_file(path)
    }
    fn now(&self) -> Duration {
        self.mem.now()
    }

    fn logger(&self) -> &Logger {
        self.mem.logger()
    }
    fn next_u64(&self) -> u64 {
        self.mem.next_u64()
    }
    fn spawn(&self, name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
        self.mem.spawn(name, body)
    }
    fn sleep(&self, d: Duration) {
        self.mem.sleep(d)
    }
    fn listen(
        &self,
        addr: std::net::SocketAddr,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvListener>> {
        self.mem.listen(addr)
    }
    fn connect(
        &self,
        addr: std::net::SocketAddr,
        timeout: Duration,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvStream>> {
        self.mem.connect(addr, timeout)
    }
    fn fill_secure_random(&self, buf: &mut [u8]) -> std::io::Result<()> {
        self.mem.fill_secure_random(buf)
    }
    fn create_private(
        &self,
        path: &std::path::Path,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvFile>> {
        self.mem.create_private(path)
    }
    fn is_private(&self, path: &std::path::Path) -> std::io::Result<bool> {
        self.mem.is_private(path)
    }
}

#[test]
fn a_scan_does_not_open_tables_outside_its_bounds() {
    let mem = Arc::new(MemEnv::new(2));
    let counting = Arc::new(CountingEnv {
        mem: mem.clone(),
        opens: Mutex::new(BTreeMap::new()),
    });
    let env: EnvRef = counting.clone();
    let db = Engine::open_with_env(&env, DIR).unwrap();
    for i in 0..50 {
        db.put(&format!("a{i:03}"), "x").unwrap();
    }
    db.flush().unwrap();
    let [a_table] = tables(&mem).try_into().unwrap();
    for i in 0..50 {
        db.put(&format!("m{i:03}"), "y").unwrap();
    }
    db.flush().unwrap();
    let m_table = tables(&mem).into_iter().find(|t| *t != a_table).unwrap();
    counting.opened();

    // Opened one at a time: a scan holds a read lock, and a second one on the
    // same thread can deadlock behind the compaction thread's write lock.
    type Open = fn(&Engine) -> std::io::Result<Scan<'_>>;
    let scans: [(&str, Open, usize, &[&PathBuf]); 6] = [
        ("all", |db| db.scan(), 100, &[&a_table, &m_table]),
        (
            "below b",
            |db| db.scan_range(None, Some("b")),
            50,
            &[&a_table],
        ),
        (
            "from m",
            |db| db.scan_range(Some("m"), None),
            50,
            &[&m_table],
        ),
        (
            "b..n",
            |db| db.scan_range(Some("b"), Some("n")),
            50,
            &[&m_table],
        ),
        ("prefix m0", |db| db.scan_prefix("m0"), 50, &[&m_table]),
        // between the two tables: neither can hold it
        ("prefix c", |db| db.scan_prefix("c"), 0, &[]),
    ];
    for (what, scan, count, opened) in scans {
        assert_eq!(rows(scan(&db).unwrap()).unwrap().len(), count, "{what}");
        let got = counting.opened();
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            opened,
            "{what}: tables opened"
        );
    }
}

// splitmix64, so the test needs nothing outside std
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn key(i: u64) -> String {
    format!("k{i:04}")
}

#[test]
fn seeked_scans_match_a_model_across_layers_tombstones_and_pages() {
    let mem = Arc::new(MemEnv::new(3));
    let mut db = open(&mem);
    let mut model: BTreeMap<String, String> = BTreeMap::new();
    let mut rng = Rng(7);
    // several flushed tables with overlapping keys, compactions, tombstones,
    // and an unflushed memtable on top: every layer a scan merges
    for round in 0..8u64 {
        for _ in 0..600 {
            let k = key(rng.below(3_000));
            if rng.below(5) == 0 {
                db.delete(&k).unwrap();
                model.remove(&k);
            } else {
                let v = format!("{round}-{}", "p".repeat(rng.below(120) as usize));
                db.put(&k, &v).unwrap();
                model.insert(k, v);
            }
        }
        match round {
            7 => {}
            3 => db.compact().unwrap(),
            _ => db.flush().unwrap(),
        }
        if round == 5 {
            drop(db);
            db = open(&mem);
        }
    }

    let probe = |rng: &mut Rng| -> String {
        match rng.below(4) {
            0 => key(rng.below(3_200)),
            1 => format!("k{}", rng.below(40)),
            2 => format!("{}", (b'a' + rng.below(26) as u8) as char),
            _ => format!("k{:04}x", rng.below(3_000)),
        }
    };
    for _ in 0..300 {
        let (s, e) = (probe(&mut rng), probe(&mut rng));
        let (start, end) = (
            (rng.below(5) != 0).then_some(s.as_str()),
            (rng.below(5) != 0).then_some(e.as_str()),
        );
        let got = rows(db.scan_range(start, end).unwrap()).unwrap();
        let want: Vec<(String, String)> = model
            .iter()
            .filter(|(k, _)| start.is_none_or(|s| k.as_str() >= s))
            .filter(|(k, _)| end.is_none_or(|e| k.as_str() < e))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(got, want, "scan_range({start:?}, {end:?})");

        let p = probe(&mut rng);
        let got = rows(db.scan_prefix(&p).unwrap()).unwrap();
        let want: Vec<_> = model
            .iter()
            .filter(|(k, _)| k.starts_with(p.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(got, want, "scan_prefix({p:?})");
    }

    // paging the way the server will: pages of 97, each starting just after
    // the last key of the previous one, add up to the whole model
    let mut paged = Vec::new();
    let mut from: Option<String> = None;
    loop {
        let start = from.as_ref().map(|k| format!("{k}\0"));
        let scan = db.scan_range(start.as_deref(), None).unwrap();
        let page: Vec<(String, String)> = scan
            .iter()
            .unwrap()
            .take(97)
            .collect::<std::io::Result<_>>()
            .unwrap();
        let done = page.len() < 97;
        from = page.last().map(|(k, _)| k.clone());
        paged.extend(page);
        if done {
            break;
        }
    }
    let all: Vec<_> = model.into_iter().collect();
    assert_eq!(paged, all);
}
