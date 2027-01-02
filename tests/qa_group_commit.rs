#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! QA for group commit (#18): adversarial tests against the v2 WAL batch
//! frame, the leader/follower queue, and recovery across v1 and v2 segments.
//!
//! Everything runs on MemEnv behind `QaEnv`, which can hold WAL or SSTable
//! fsyncs, panic inside a WAL fsync, and simulate power loss at the Nth sync
//! point (file fsync or directory sync) atomically with respect to every
//! other env call, so nothing acked after the "crash" can sneak through.

use std::collections::BTreeMap;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use youdaheDB::env::{Env, EnvFile, EnvLock, EnvRef, EnvThread, MemEnv, ThreadBody};
use youdaheDB::log::Logger;
use youdaheDB::Engine;

const DIR: &str = "/db";

fn seg(n: u64) -> PathBuf {
    PathBuf::from(DIR).join(format!("wal-{n:06}.log"))
}

// ---------------------------------------------------------------- env rig

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Wal,
    Sst,
    Other,
}

fn kind_of(path: &Path) -> Kind {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if name.starts_with("wal-") {
        Kind::Wal
    } else if name.starts_with("sst-") {
        Kind::Sst
    } else {
        Kind::Other
    }
}

#[derive(Default)]
struct Ctl {
    // true once the simulated power loss happened: every mutating call fails
    dead: RwLock<bool>,
    // sync points started (file fsyncs and directory syncs), and WAL fsyncs
    syncs: AtomicUsize,
    wal_syncs: AtomicUsize,
    sst_syncs: AtomicUsize,
    // the sync point with this 1-based number loses power instead (0 = never)
    crash_at: AtomicUsize,
    // the WAL fsync with this 1-based number panics (0 = never)
    panic_wal_at: AtomicUsize,
    // (hold WAL fsyncs, hold SSTable fsyncs)
    hold: Mutex<(bool, bool)>,
    cv: Condvar,
}

struct QaEnv {
    mem: Arc<MemEnv>,
    ctl: Arc<Ctl>,
}

impl Ctl {
    fn hold_wal(&self, on: bool) {
        self.hold.lock().unwrap().0 = on;
        self.cv.notify_all();
    }
    fn hold_sst(&self, on: bool) {
        self.hold.lock().unwrap().1 = on;
        self.cv.notify_all();
    }
    fn wait_for(&self, counter: &AtomicUsize, n: usize) {
        let mut g = self.hold.lock().unwrap();
        let mut waited = 0;
        while counter.load(SeqCst) < n {
            waited += 1;
            assert!(waited < 3000, "waited 30s for sync #{n}");
            g = self
                .cv
                .wait_timeout(g, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }
    fn alive<T>(&self, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let dead = self.dead.read().unwrap_or_else(|e| e.into_inner());
        if *dead {
            return Err(io::Error::other("power lost"));
        }
        f()
    }
    fn sync_point(
        &self,
        mem: &MemEnv,
        kind: Kind,
        f: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        {
            let mut g = self.hold.lock().unwrap();
            let n = match kind {
                Kind::Wal => self.wal_syncs.fetch_add(1, SeqCst) + 1,
                Kind::Sst => self.sst_syncs.fetch_add(1, SeqCst) + 1,
                Kind::Other => 0,
            };
            self.cv.notify_all();
            while (kind == Kind::Wal && g.0) || (kind == Kind::Sst && g.1) {
                g = self.cv.wait(g).unwrap();
            }
            drop(g);
            if kind == Kind::Wal && self.panic_wal_at.load(SeqCst) == n {
                panic!("injected panic inside WAL fsync #{n}");
            }
        }
        let n = self.syncs.fetch_add(1, SeqCst) + 1;
        if self.crash_at.load(SeqCst) == n {
            let mut dead = self.dead.write().unwrap_or_else(|e| e.into_inner());
            if !*dead {
                *dead = true;
                mem.crash();
            }
            return Err(io::Error::other("power lost during sync"));
        }
        self.alive(f)
    }
}

struct QaFile {
    inner: Box<dyn EnvFile>,
    kind: Kind,
    mem: Arc<MemEnv>,
    ctl: Arc<Ctl>,
}

impl Read for QaFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}
impl Write for QaFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let inner = &mut self.inner;
        self.ctl.alive(|| inner.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
impl Seek for QaFile {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}
impl EnvFile for QaFile {
    fn sync_all(&self) -> io::Result<()> {
        self.ctl
            .sync_point(&self.mem, self.kind, || self.inner.sync_all())
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.ctl.alive(|| self.inner.set_len(len))
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
}

impl QaEnv {
    fn wrap(&self, path: &Path, f: io::Result<Box<dyn EnvFile>>) -> io::Result<Box<dyn EnvFile>> {
        Ok(Box::new(QaFile {
            inner: f?,
            kind: kind_of(path),
            mem: self.mem.clone(),
            ctl: self.ctl.clone(),
        }))
    }
}

impl Env for QaEnv {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.wrap(path, self.mem.open_read(path))
    }
    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        let f = self.ctl.alive(|| self.mem.open_rw(path));
        self.wrap(path, f)
    }
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        let f = self.ctl.alive(|| self.mem.open_append(path));
        self.wrap(path, f)
    }
    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        let f = self.ctl.alive(|| self.mem.create_truncate(path));
        self.wrap(path, f)
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.ctl.alive(|| self.mem.rename(from, to))
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.ctl.alive(|| self.mem.remove_file(path))
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.mem.read_dir(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.ctl.alive(|| self.mem.create_dir_all(path))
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
        self.ctl
            .sync_point(&self.mem, Kind::Other, || self.mem.sync_dir(path))
    }
    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.ctl.alive(|| self.mem.lock_file(path))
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

struct Rig {
    mem: Arc<MemEnv>,
    ctl: Arc<Ctl>,
    env: EnvRef,
}

impl Rig {
    fn new(seed: u64) -> Self {
        Self::on(Arc::new(MemEnv::new(seed)))
    }
    // a fresh "process" over the same disk
    fn on(mem: Arc<MemEnv>) -> Self {
        let ctl = Arc::new(Ctl::default());
        let env: EnvRef = Arc::new(QaEnv {
            mem: mem.clone(),
            ctl: ctl.clone(),
        });
        Rig { mem, ctl, env }
    }
    fn try_open(&self) -> io::Result<Engine> {
        Engine::open_with_env(&self.env, DIR)
    }
    fn open(&self) -> Engine {
        self.try_open().unwrap()
    }
    // power loss, then a new process on the same disk
    fn crash(&self) -> Rig {
        self.mem.crash();
        Rig::on(self.mem.clone())
    }
}

// Runs `f` on a thread; the receiver yields Ok(result) or Err(panic message).
fn spawn_timed<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> mpsc::Receiver<Result<T, String>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| {
            p.downcast_ref::<String>()
                .cloned()
                .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
                .unwrap_or_default()
        });
        let _ = tx.send(r);
    });
    rx
}

fn wait<T>(rx: &mpsc::Receiver<Result<T, String>>, what: &str) -> Result<T, String> {
    rx.recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("{what}: hung for 30s (deadlock?)"))
}

fn scan_all(db: &Engine) -> BTreeMap<String, String> {
    let scan = db.scan().unwrap();
    let out = scan.iter().unwrap().map(|r| r.unwrap()).collect();
    out
}

// ---------------------------------------------------------- frame encoder

fn crc_update(crc: u32, bytes: &[u8]) -> u32 {
    bytes.iter().fold(crc, |crc, &b| {
        (0..8).fold(crc ^ b as u32, |c, _| {
            (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())
        })
    })
}

fn salted(salt: u32, bytes: &[u8]) -> u32 {
    !crc_update(crc_update(!0, &salt.to_le_bytes()), bytes)
}

fn header(magic: &[u8; 8], salt: u32) -> Vec<u8> {
    let mut out = magic.to_vec();
    out.extend(salt.to_le_bytes());
    let crc = !crc_update(!0, &out);
    out.extend(crc.to_le_bytes());
    out
}

fn body_of(entries: &[(&str, Option<&str>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for &(k, v) in entries {
        body.extend((k.len() as u32).to_le_bytes());
        body.extend(v.map_or(u32::MAX, |v| v.len() as u32).to_le_bytes());
        body.extend(k.as_bytes());
        body.extend(v.unwrap_or("").as_bytes());
    }
    body
}

// a frame with arbitrary head fields, both checksums valid for `salt`
fn raw_frame(salt: u32, count: u32, body_len: u32, body: &[u8]) -> Vec<u8> {
    let mut head = Vec::new();
    head.extend(count.to_le_bytes());
    head.extend(body_len.to_le_bytes());
    head.extend(salted(salt, body).to_le_bytes());
    let mut out = salted(salt, &head).to_le_bytes().to_vec();
    out.extend(head);
    out.extend(body);
    out
}

fn frame(salt: u32, entries: &[(&str, Option<&str>)]) -> Vec<u8> {
    let body = body_of(entries);
    raw_frame(salt, entries.len() as u32, body.len() as u32, &body)
}

fn v1_record(salt: u32, k: &str, v: Option<&str>) -> Vec<u8> {
    let mut body = k.as_bytes().to_vec();
    body.extend(v.unwrap_or("").as_bytes());
    let mut head = Vec::new();
    head.extend((k.len() as u32).to_le_bytes());
    head.extend(v.map_or(u32::MAX, |v| v.len() as u32).to_le_bytes());
    head.extend(salted(salt, &body).to_le_bytes());
    let mut out = salted(salt, &head).to_le_bytes().to_vec();
    out.extend(head);
    out.extend(body);
    out
}

// Walks a v2 segment: (entries per frame, frame end offsets). Panics if any
// byte doesn't belong to a whole, valid frame.
fn parse_v2(bytes: &[u8]) -> Vec<usize> {
    assert_eq!(&bytes[..8], b"YDBWAL02");
    let salt = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let mut pos = 16;
    let mut ends = Vec::new();
    while pos < bytes.len() {
        let h = &bytes[pos..pos + 16];
        let u = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
        assert_eq!(salted(salt, &h[4..]), u(0), "bad head at {pos}");
        let body_len = u(8) as usize;
        let body = &bytes[pos + 16..pos + 16 + body_len];
        assert_eq!(salted(salt, body), u(12), "bad body at {pos}");
        pos += 16 + body_len;
        ends.push(pos);
    }
    assert_eq!(pos, bytes.len());
    ends
}

// A database whose only live segment (wal-000000) is replaced by `frames`
// after its v2 header. Returns the disk and the segment's salt.
fn planted(seed: u64, frames: &[Vec<u8>]) -> (Arc<MemEnv>, Vec<u8>) {
    let rig = Rig::new(seed);
    drop(rig.open());
    let mut bytes = rig.mem.read_all(&seg(0)).unwrap();
    assert_eq!(bytes.len(), 16);
    for f in frames {
        bytes.extend(f);
    }
    rig.mem.write_all(&seg(0), &bytes).unwrap();
    (rig.mem.clone(), bytes)
}

fn salt_of(mem: &MemEnv, path: &Path) -> u32 {
    let b = mem.read_all(path).unwrap();
    u32::from_le_bytes(b[8..12].try_into().unwrap())
}

// copy of a disk, so every mutation starts from the same image
fn clone_disk(mem: &MemEnv, seed: u64) -> Arc<MemEnv> {
    let fresh = Arc::new(MemEnv::new(seed));
    for (path, bytes) in mem.image() {
        fresh.create_dir_all(path.parent().unwrap()).unwrap();
        fresh.write_all(&path, &bytes).unwrap();
    }
    fresh
}

type Batch = Vec<(String, Option<String>)>;

fn batches() -> Vec<Batch> {
    let sizes = [1usize, 3, 7, 2, 5, 4];
    let mut out = Vec::new();
    for (f, &n) in sizes.iter().enumerate() {
        let mut b: Batch = (0..n)
            .map(|i| {
                (
                    format!("f{f}-{i}"),
                    Some(format!("val-{f}-{i}-{}", "z".repeat(f * 3))),
                )
            })
            .collect();
        if f == 4 {
            // a delete of an older key and an overwrite inside one frame
            b.push(("f0-0".into(), None));
            b.push(("f2-1".into(), Some("over".into())));
        }
        out.push(b);
    }
    out
}

fn model(bs: &[Batch]) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    for b in bs {
        for (k, v) in b {
            match v {
                Some(v) => m.insert(k.clone(), v.clone()),
                None => m.remove(k),
            };
        }
    }
    m
}

fn encode_batches(salt: u32, bs: &[Batch]) -> Vec<Vec<u8>> {
    bs.iter()
        .map(|b| {
            let e: Vec<(&str, Option<&str>)> =
                b.iter().map(|(k, v)| (k.as_str(), v.as_deref())).collect();
            frame(salt, &e)
        })
        .collect()
}

// a multi-frame segment plus where each frame ends
fn multi_frame_disk(seed: u64) -> (Arc<MemEnv>, Vec<u8>, Vec<usize>, Vec<Batch>) {
    let probe = Rig::new(seed);
    drop(probe.open());
    let salt = salt_of(&probe.mem, &seg(0));
    let bs = batches();
    let frames = encode_batches(salt, &bs);
    let (mem, bytes) = planted(seed, &frames);
    assert_eq!(salt_of(&mem, &seg(0)), salt, "same seed, same salt");
    let ends = parse_v2(&bytes);
    assert_eq!(ends.len(), bs.len());
    (mem, bytes, ends, bs)
}

// ---------------------------------------------- replay vs damaged frames

// sanity: the hand-built frames are what the engine accepts
#[test]
fn qa_planted_multi_entry_frames_replay() {
    let (mem, _, _, bs) = multi_frame_disk(11);
    let db = Rig::on(mem).open();
    assert_eq!(scan_all(&db), model(&bs));
}

// Flip every bit pattern 0xFF into every byte of a 6-frame log. Each open
// must either keep everything but exactly the last frame (damage inside the
// last frame), or fail and leave the file as it was. Nothing else.
#[test]
fn qa_every_byte_flip_drops_only_the_last_frame_or_refuses() {
    let (mem, bytes, ends, bs) = multi_frame_disk(12);
    let last_start = ends[ends.len() - 2];
    let all_but_last = model(&bs[..bs.len() - 1]);
    let mut opened = 0;
    let mut refused = 0;
    for p in 0..bytes.len() {
        let disk = clone_disk(&mem, 1000 + p as u64);
        let mut bad = bytes.clone();
        bad[p] ^= 0xFF;
        disk.write_all(&seg(0), &bad).unwrap();
        let rig = Rig::on(disk.clone());
        match rig.try_open() {
            Ok(db) => {
                opened += 1;
                assert!(
                    p >= last_start,
                    "flip at {p} (frame before the last) opened: {:?}",
                    scan_all(&db)
                );
                assert_eq!(scan_all(&db), all_but_last, "flip at {p}");
                assert_eq!(
                    disk.read_all(&seg(0)).unwrap(),
                    bytes[..last_start],
                    "flip at {p}: torn frame not cut back to the frame boundary"
                );
                // appends after the cut land where replay can reach them
                db.put("after", "ok").unwrap();
                drop(db);
                let db = rig.crash().open();
                assert_eq!(db.get("after").unwrap(), Some("ok".into()), "flip at {p}");
            }
            Err(_) => {
                refused += 1;
                assert_eq!(disk.read_all(&seg(0)).unwrap(), bad, "flip at {p}: touched");
            }
        }
    }
    eprintln!(
        "{} flips: {opened} opened (last frame dropped), {refused} refused",
        bytes.len()
    );
    assert_eq!(opened, bytes.len() - last_start);
}

// Truncate at every length: replay must return exactly the frames that are
// whole in the prefix, and cut the partial one off.
#[test]
fn qa_every_truncation_keeps_exactly_the_whole_frames() {
    let (mem, bytes, ends, bs) = multi_frame_disk(13);
    for len in 0..=bytes.len() {
        let disk = clone_disk(&mem, 2000 + len as u64);
        disk.write_all(&seg(0), &bytes[..len]).unwrap();
        let rig = Rig::on(disk.clone());
        let db = rig
            .try_open()
            .unwrap_or_else(|e| panic!("truncated to {len}: refused to open: {e}"));
        let whole = ends.iter().filter(|&&e| e <= len).count();
        assert_eq!(scan_all(&db), model(&bs[..whole]), "truncated to {len}");
        db.put("after", "ok").unwrap();
        drop(db);
        let db = rig.crash().open();
        assert_eq!(
            scan_all(&db).len(),
            model(&bs[..whole]).len() + 1,
            "len {len}"
        );
    }
}

// ------------------------------------------------- crafted valid frames

// Frames with both checksums valid (right salt) but nonsense inside. None
// may panic or allocate from the length; a frame that passed its checksum
// must not open with partial or invented data.
#[test]
fn qa_crafted_frames_with_valid_checksums() {
    let probe = Rig::new(21);
    drop(probe.open());
    let salt = salt_of(&probe.mem, &seg(0));
    let good = frame(salt, &[("good", Some("1"))]);
    let after = frame(salt, &[("after", Some("2"))]);

    let one = body_of(&[("k", Some("v"))]);
    let mut trailing = one.clone();
    trailing.extend([1, 2, 3]);
    let mut big_key = Vec::new();
    big_key.extend((64 * 1024u32 + 1).to_le_bytes());
    big_key.extend(0u32.to_le_bytes());
    let mut huge_key = Vec::new();
    huge_key.extend(0xFFFF_FFF0u32.to_le_bytes());
    huge_key.extend(0u32.to_le_bytes());
    let mut huge_val = Vec::new();
    huge_val.extend(1u32.to_le_bytes());
    huge_val.extend((u32::MAX - 1).to_le_bytes());
    huge_val.push(b'k');
    let mut bad_utf8 = Vec::new();
    bad_utf8.extend(1u32.to_le_bytes());
    bad_utf8.extend(0u32.to_le_bytes());
    bad_utf8.push(0xFF);

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("count=0 body_len=0", raw_frame(salt, 0, 0, &[])),
        (
            "count=0 with a body",
            raw_frame(salt, 0, one.len() as u32, &one),
        ),
        (
            "count=u32::MAX",
            raw_frame(salt, u32::MAX, one.len() as u32, &one),
        ),
        (
            "count=2, one entry",
            raw_frame(salt, 2, one.len() as u32, &one),
        ),
        (
            "trailing bytes",
            raw_frame(salt, 1, trailing.len() as u32, &trailing),
        ),
        ("key_len over max", raw_frame(salt, 1, 8, &big_key)),
        ("key_len ~4GiB", raw_frame(salt, 1, 8, &huge_key)),
        ("val_len ~4GiB", raw_frame(salt, 1, 9, &huge_val)),
        ("non-utf8 key", raw_frame(salt, 1, 9, &bad_utf8)),
        // body_len claims more than is there, crc over the real bytes
        ("body_len=u32::MAX", raw_frame(salt, 1, u32::MAX, &one)),
        ("body_len=16MiB", raw_frame(salt, 1, 16 << 20, &one)),
        ("body_len=16MiB+1", raw_frame(salt, 1, (16 << 20) + 1, &one)),
    ];

    let mut report = Vec::new();
    for (i, (name, crafted)) in cases.iter().enumerate() {
        for middle in [false, true] {
            let mut frames = vec![good.clone(), crafted.clone()];
            if middle {
                frames.push(after.clone());
            }
            let (mem, bytes) = planted(21, &frames);
            let mem2 = mem.clone();
            let rx = spawn_timed(move || {
                Rig::on(mem2)
                    .try_open()
                    .map(|db| scan_all(&db))
                    .map_err(|e| e.to_string())
            });
            let outcome = wait(&rx, name).unwrap_or_else(|p| {
                panic!("case {i} {name} (middle={middle}): open panicked: {p}")
            });
            match &outcome {
                Ok(state) => {
                    assert!(
                        !middle,
                        "{name}: opened past damage with a frame behind it: {state:?}"
                    );
                    let expect: BTreeMap<_, _> = [("good".to_string(), "1".to_string())].into();
                    assert_eq!(state, &expect, "{name}: opened with invented data");
                    report.push(format!("{name} (last): dropped silently"));
                }
                Err(e) => {
                    assert_eq!(
                        mem.read_all(&seg(0)).unwrap(),
                        bytes,
                        "{name}: refused but touched"
                    );
                    if !middle {
                        report.push(format!("{name} (last): refused: {e}"));
                    }
                }
            }
        }
    }
    for line in report {
        eprintln!("{line}");
    }
}

// A value that contains a byte-perfect frame for the segment's salt. Tear
// the outer frame (power loss mid-fsync) and reopen. The embedded frame must
// never be replayed. Without the salt (wrong salt), the torn tail must be
// dropped normally.
#[test]
fn qa_frame_embedded_in_a_value() {
    let probe = Rig::new(31);
    drop(probe.open());
    let salt = salt_of(&probe.mem, &seg(0));

    // a frame whose bytes are all ASCII, so it fits in a String value
    let ascii_frame = |salt: u32| {
        (0u64..1_000_000)
            .map(|j| frame(salt, &[(&format!("inj{j}"), Some("pwned"))]))
            .find(|f| f.iter().all(|&b| b < 0x80))
            .expect("no ascii frame found")
    };

    for (label, s) in [("wrong salt", salt ^ 0x5A5A_5A5A), ("right salt", salt)] {
        let inner = ascii_frame(s);
        let inner_key = String::from_utf8(inner[24..inner.len() - 5].to_vec()).unwrap();
        let value = format!("AAAA{}BBBBBBBB", String::from_utf8(inner.clone()).unwrap());

        let rig = Rig::new(31);
        let db = rig.open();
        assert_eq!(salt_of(&rig.mem, &seg(0)), salt);
        db.put("before", "ok").unwrap();
        db.put("victim", &value).unwrap();
        drop(db);
        // tear the last frame: lose its last 4 bytes, the embedded frame stays
        let mut bytes = rig.mem.read_all(&seg(0)).unwrap();
        bytes.truncate(bytes.len() - 4);
        rig.mem.write_all(&seg(0), &bytes).unwrap();

        match rig.crash().try_open() {
            Ok(db) => {
                assert_eq!(
                    db.get(&inner_key).unwrap(),
                    None,
                    "{label}: embedded frame replayed"
                );
                assert_eq!(db.get("victim").unwrap(), None, "{label}");
                assert_eq!(db.get("before").unwrap(), Some("ok".into()), "{label}");
                eprintln!("{label}: torn frame dropped, embedded frame ignored");
            }
            Err(e) => {
                assert_eq!(
                    label, "right salt",
                    "without the salt a torn tail must be dropped, got: {e}"
                );
                assert_eq!(
                    rig.mem.read_all(&seg(0)).unwrap(),
                    bytes,
                    "refused but touched"
                );
                eprintln!("{label}: refused to open after a crash tore the frame: {e}");
            }
        }
    }
}

// -------------------------------------------------- leader / followers

// the held lead writer, and one receiver per queued job
type Piled<T> = (Timed<io::Result<()>>, Vec<Timed<T>>);
type Timed<T> = mpsc::Receiver<Result<T, String>>;

// Holds the first writer in its WAL fsync and queues `n` jobs behind it.
fn pile_up<T: Send + 'static>(
    rig: &Rig,
    db: &Engine,
    n: usize,
    job: impl Fn(&Engine, usize) -> T + Send + Sync + 'static,
) -> Piled<T> {
    pile_up_with(rig, db, "v".into(), n, job)
}

fn pile_up_with<T: Send + 'static>(
    rig: &Rig,
    db: &Engine,
    lead_value: String,
    n: usize,
    job: impl Fn(&Engine, usize) -> T + Send + Sync + 'static,
) -> Piled<T> {
    let base = rig.ctl.wal_syncs.load(SeqCst);
    rig.ctl.hold_wal(true);
    let lead = {
        let db = db.clone();
        spawn_timed(move || db.put("pile-lead", &lead_value))
    };
    rig.ctl.wait_for(&rig.ctl.wal_syncs, base + 1);
    let job = Arc::new(job);
    let rxs = (0..n)
        .map(|i| {
            let db = db.clone();
            let job = job.clone();
            spawn_timed(move || job(&db, i))
        })
        .collect();
    // every follower queues behind the held leader before it is released
    while db.queued_requests() < n {
        thread::yield_now();
    }
    (lead, rxs)
}

// The group's leader panics inside its fsync. No follower may hang; every
// writer in the group gets an error (or the leader's panic); later calls
// return instead of hanging; a reopen recovers.
#[test]
fn qa_panic_in_the_leaders_fsync() {
    let rig = Rig::new(41);
    let db = rig.open();
    db.put("before", "ok").unwrap();
    let base = rig.ctl.wal_syncs.load(SeqCst);
    rig.ctl.panic_wal_at.store(base + 2, SeqCst);
    let (lead, rxs) = pile_up(&rig, &db, 12, |db, i| db.put(&format!("p{i:02}"), "v"));
    rig.ctl.hold_wal(false);
    wait(&lead, "lead").unwrap().unwrap();
    let (mut panicked, mut failed) = (0, 0);
    for (i, rx) in rxs.iter().enumerate() {
        match wait(rx, &format!("follower {i}")) {
            Err(msg) => {
                assert!(msg.contains("injected panic"), "{msg}");
                panicked += 1;
            }
            Ok(Err(_)) => failed += 1,
            Ok(Ok(())) => panic!("follower {i} acked a write from the panicked group"),
        }
    }
    eprintln!("group of 12: {panicked} panicked (its leader), {failed} got an error");
    assert_eq!(panicked, 1);
    assert_eq!(failed, 11);

    // later writes and reads must return, not hang
    let d = db.clone();
    let later = wait(&spawn_timed(move || d.put("later", "x")), "put after panic").unwrap();
    let d = db.clone();
    let read = wait(&spawn_timed(move || d.get("before")), "get after panic").unwrap();
    eprintln!("put after the panic: {later:?}; get after the panic: {read:?}");

    drop(db);
    let db = rig.crash().open();
    assert_eq!(db.get("before").unwrap(), Some("ok".into()));
    assert_eq!(db.get("pile-lead").unwrap(), Some("v".into()));
    for i in 0..12 {
        assert_eq!(
            db.get(&format!("p{i:02}")).unwrap(),
            None,
            "unsynced group survived"
        );
    }
    db.put("again", "ok").unwrap();
}

// Puts and deletes on one hot key from 64 writers, all in one group: the
// value in memory and the value after replay must agree, and must be one of
// the writes.
#[test]
fn qa_same_key_puts_and_deletes_in_one_group_agree_with_replay() {
    let rig = Rig::new(51);
    let db = rig.open();
    db.put("hot", "initial").unwrap();
    let base = rig.ctl.wal_syncs.load(SeqCst);
    let (lead, rxs) = pile_up(&rig, &db, 64, |db, i| {
        if i % 3 == 0 {
            db.delete("hot")
        } else {
            db.put("hot", &format!("w{i}"))
        }
    });
    rig.ctl.hold_wal(false);
    wait(&lead, "lead").unwrap().unwrap();
    for rx in &rxs {
        wait(rx, "writer").unwrap().unwrap();
    }
    assert_eq!(rig.ctl.wal_syncs.load(SeqCst) - base, 2, "not one group");
    let mem_value = db.get("hot").unwrap();
    eprintln!("hot after the group: {mem_value:?}");
    assert_ne!(mem_value.as_deref(), Some("initial"));
    drop(db);
    let db = rig.crash().open();
    assert_eq!(
        db.get("hot").unwrap(),
        mem_value,
        "memory and replay disagree"
    );
}

// Many groups, a few hot keys, flushes in between: full state in memory
// equals full state after a crash, and each key's final state is the last op
// some thread did on it.
#[test]
fn qa_hot_keys_across_groups_and_flushes_memory_equals_replay() {
    let rig = Rig::new(52);
    let db = rig.open();
    let threads = 16;
    let per = 300;
    type LastOps = Vec<BTreeMap<String, Option<String>>>;
    let last_ops: Arc<Mutex<LastOps>> = Arc::new(Mutex::new(vec![BTreeMap::new(); threads]));
    let hs: Vec<_> = (0..threads)
        .map(|t| {
            let db = db.clone();
            let last_ops = last_ops.clone();
            thread::spawn(move || {
                let pad = "p".repeat(2048);
                for i in 0..per {
                    let key = format!("hot{}", (t * 7 + i) % 4);
                    let v = if (t + i) % 5 == 0 {
                        db.delete(&key).unwrap();
                        None
                    } else {
                        let v = format!("{t}:{i}:{pad}");
                        db.put(&key, &v).unwrap();
                        Some(v)
                    };
                    // bulk to cross flushes
                    db.put(&format!("bulk-{t}-{i}"), &pad).unwrap();
                    last_ops.lock().unwrap()[t].insert(key, v);
                    if t == 0 && i % 100 == 99 {
                        db.flush().unwrap();
                    }
                }
            })
        })
        .collect();
    for h in hs {
        h.join().unwrap();
    }
    let state = scan_all(&db);
    let last_ops = last_ops.lock().unwrap();
    for k in 0..4 {
        let key = format!("hot{k}");
        let got = state.get(&key).cloned();
        assert!(
            last_ops.iter().any(|m| m.get(&key) == Some(&got)),
            "{key} = {:?} is no thread's last op",
            got.map(|v| v[..v.find(":p").unwrap_or(v.len())].to_string())
        );
    }
    drop(db);
    let db = rig.crash().open();
    assert!(
        scan_all(&db) == state,
        "memory and replay disagree after a crash"
    );
}

// A group whose writes carry the memtable over its limit: the group lands
// whole, the leader flushes, and everything survives a crash.
#[test]
fn qa_group_straddles_a_memtable_fill() {
    let rig = Rig::new(61);
    let db = rig.open();
    let big = "b".repeat(64 * 1024);
    for i in 0..60 {
        db.put(&format!("pre{i:02}"), &big).unwrap(); // ~3.84 MiB
    }
    assert_eq!(db.sstable_count().unwrap(), 0);
    let (lead, rxs) = pile_up(&rig, &db, 100, |db, i| {
        db.put(&format!("g{i:03}"), &"g".repeat(4096))
    });
    rig.ctl.hold_wal(false);
    wait(&lead, "lead").unwrap().unwrap();
    for rx in &rxs {
        wait(rx, "writer").unwrap().unwrap();
    }
    db.wait_for_background(); // the flush runs on its own thread (#16)
    assert!(
        db.sstable_count().unwrap() >= 1,
        "the group that filled the memtable didn't flush"
    );
    let check = |db: &Engine| {
        for i in 0..60 {
            assert_eq!(
                db.get(&format!("pre{i:02}")).unwrap().as_deref(),
                Some(&*big)
            );
        }
        for i in 0..100 {
            assert_eq!(db.get(&format!("g{i:03}")).unwrap(), Some("g".repeat(4096)));
        }
    };
    check(&db);
    drop(db);
    check(&rig.crash().open());
}

// A flush is held inside its SSTable fsync. Writers arriving meanwhile must
// still commit (in groups) without waiting for it, and everything survives.
#[test]
fn qa_groups_commit_while_a_flush_is_mid_write() {
    let rig = Rig::new(62);
    let db = rig.open();
    for i in 0..100 {
        db.put(&format!("old{i:03}"), &"o".repeat(1000)).unwrap();
    }
    rig.ctl.hold_sst(true);
    let flusher = {
        let db = db.clone();
        spawn_timed(move || db.flush())
    };
    rig.ctl.wait_for(&rig.ctl.sst_syncs, 1);
    let writers: Vec<_> = (0..64)
        .map(|t| {
            let db = db.clone();
            spawn_timed(move || {
                for i in 0..10 {
                    db.put(&format!("new{t:02}-{i}"), "n")?;
                }
                db.delete(&format!("old{t:03}"))
            })
        })
        .collect();
    for (t, rx) in writers.iter().enumerate() {
        let r = rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap_or_else(|_| panic!("writer {t} blocked behind a flush mid-write"));
        r.unwrap().unwrap();
    }
    assert!(
        flusher.try_recv().is_err(),
        "flush finished while its fsync was held"
    );
    rig.ctl.hold_sst(false);
    wait(&flusher, "flush").unwrap().unwrap();
    let check = |db: &Engine| {
        for i in 0..100 {
            let want = if i < 64 { None } else { Some("o".repeat(1000)) };
            assert_eq!(db.get(&format!("old{i:03}")).unwrap(), want, "old{i}");
        }
        for t in 0..64 {
            for i in 0..10 {
                assert_eq!(db.get(&format!("new{t:02}-{i}")).unwrap(), Some("n".into()));
            }
        }
    };
    check(&db);
    drop(db);
    check(&rig.crash().open());
}

// Fill segment 0 to just under the 1 MiB rotation size, then commit a large
// group: no frame may straddle two files, both segments replay, and a torn
// group in the newest segment drops whole.
#[test]
fn qa_rotation_at_a_group_boundary() {
    let rig = Rig::new(71);
    let db = rig.open();
    let v = "r".repeat(60 * 1024);
    let mut n = 0;
    while rig.mem.read_all(&seg(0)).unwrap().len() < 1024 * 1024 - 70 * 1024 {
        db.put(&format!("fill{n:03}"), &v).unwrap();
        n += 1;
    }
    // the lead write starts under the limit and pushes seg0 past it; the
    // group queued behind it must rotate first
    let lead_value = "L".repeat(100 * 1024);
    let (lead, rxs) = pile_up_with(&rig, &db, lead_value.clone(), 200, |db, i| {
        db.put(&format!("grp{i:03}"), &"q".repeat(4096))
    });
    rig.ctl.hold_wal(false);
    wait(&lead, "lead").unwrap().unwrap();
    for rx in &rxs {
        wait(rx, "writer").unwrap().unwrap();
    }
    let s0 = rig.mem.read_all(&seg(0)).unwrap();
    let s1 = rig
        .mem
        .read_all(&seg(1))
        .expect("the group should have rotated to segment 1");
    parse_v2(&s0);
    let f1 = parse_v2(&s1);
    eprintln!(
        "seg0 {} bytes, seg1 {} bytes in {} frame(s)",
        s0.len(),
        s1.len(),
        f1.len()
    );
    assert!(
        s0.len() >= 1024 * 1024,
        "lead should push seg0 past the limit"
    );
    drop(db);

    let rig = rig.crash();
    let db = rig.open();
    for i in 0..n {
        assert_eq!(
            db.get(&format!("fill{i:03}")).unwrap().as_deref(),
            Some(&*v)
        );
    }
    assert_eq!(db.get("pile-lead").unwrap(), Some(lead_value.clone()));
    for i in 0..200 {
        assert_eq!(
            db.get(&format!("grp{i:03}")).unwrap(),
            Some("q".repeat(4096))
        );
    }
    drop(db);

    // tear the newest segment's last frame
    let mut s1 = rig.mem.read_all(&seg(1)).unwrap();
    let last_start = if f1.len() > 1 { f1[f1.len() - 2] } else { 16 };
    s1.truncate(last_start + (s1.len() - last_start) / 2);
    rig.mem.write_all(&seg(1), &s1).unwrap();
    let db = rig.crash().open();
    let survived = (0..200)
        .filter(|i| db.get(&format!("grp{i:03}")).unwrap().is_some())
        .count();
    assert_eq!(db.get("pile-lead").unwrap(), Some(lead_value));
    assert_eq!(
        db.get(&format!("fill{:03}", n - 1)).unwrap().as_deref(),
        Some(&*v)
    );
    eprintln!("after tearing the last frame of seg1: {survived}/200 of the group survived");
    assert!(survived < 200, "the torn frame survived");
}

// Writers, readers, and a thread calling flush() and compact() in a loop.
// Readers watch per-writer counters, which must never go backwards.
#[test]
#[ignore = "stress: minutes, dominated by compact() holding the write lock; re-enable once #17 moves compaction off the lock"]
fn qa_flush_and_compact_race_writers_and_readers() {
    let rig = Rig::new(81);
    let db = rig.open();
    let writers = 8;
    let per = 400;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let w: Vec<_> = (0..writers)
        .map(|t| {
            let db = db.clone();
            thread::spawn(move || {
                let pad = "w".repeat(3000);
                for i in 0..per {
                    db.put(&format!("data-{t}-{i:04}"), &format!("{i}{pad}"))
                        .unwrap();
                    db.put(&format!("ctr-{t}"), &format!("{i:06}")).unwrap();
                    if i % 4 == 3 {
                        db.delete(&format!("data-{t}-{:04}", i - 1)).unwrap();
                    }
                }
            })
        })
        .collect();
    let maint = {
        let db = db.clone();
        let stop = stop.clone();
        thread::spawn(move || {
            let mut rounds = 0;
            while !stop.load(SeqCst) {
                db.flush().unwrap();
                db.compact().unwrap();
                rounds += 1;
            }
            rounds
        })
    };
    let readers: Vec<_> = (0..2)
        .map(|_| {
            let db = db.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                let mut seen = vec![String::new(); writers];
                while !stop.load(SeqCst) {
                    for (t, last) in seen.iter_mut().enumerate() {
                        if let Some(v) = db.get(&format!("ctr-{t}")).unwrap() {
                            assert!(v >= *last, "ctr-{t} went back from {last} to {v}");
                            *last = v;
                        }
                    }
                }
            })
        })
        .collect();
    for h in w {
        h.join().unwrap();
    }
    stop.store(true, SeqCst);
    let rounds = maint.join().unwrap();
    for r in readers {
        r.join().unwrap();
    }
    eprintln!(
        "{rounds} flush+compact rounds, {} tables",
        db.sstable_count().unwrap()
    );
    let check = |db: &Engine| {
        for t in 0..writers {
            assert_eq!(
                db.get(&format!("ctr-{t}")).unwrap(),
                Some(format!("{:06}", per - 1))
            );
            for i in 0..per {
                let got = db.get(&format!("data-{t}-{i:04}")).unwrap();
                if i % 4 == 2 {
                    assert_eq!(got, None, "data-{t}-{i} came back");
                } else {
                    assert!(
                        got.is_some_and(|g| g.starts_with(&format!("{i}w"))),
                        "data-{t}-{i}"
                    );
                }
            }
        }
    };
    check(&db);
    drop(db);
    check(&rig.crash().open());
}

// 2000 writer threads at once: nothing hangs, nothing is lost, fsyncs are
// shared.
#[test]
fn qa_two_thousand_concurrent_writers() {
    let rig = Rig::new(91);
    let db = rig.open();
    let base = rig.ctl.wal_syncs.load(SeqCst);
    let rxs: Vec<_> = (0..2000)
        .map(|t| {
            let db = db.clone();
            spawn_timed(move || {
                for i in 0..3 {
                    db.put(&format!("t{t:04}-{i}"), &format!("{t}.{i}"))?;
                }
                Ok::<_, io::Error>(())
            })
        })
        .collect();
    for (t, rx) in rxs.iter().enumerate() {
        wait(rx, &format!("writer {t}")).unwrap().unwrap();
    }
    let syncs = rig.ctl.wal_syncs.load(SeqCst) - base;
    eprintln!("6000 writes, {syncs} WAL fsyncs");
    assert!(syncs < 6000);
    drop(db);
    let db = rig.crash().open();
    for t in 0..2000 {
        for i in 0..3 {
            assert_eq!(
                db.get(&format!("t{t:04}-{i}")).unwrap(),
                Some(format!("{t}.{i}"))
            );
        }
    }
}

// ------------------------------------------------ crash at every sync point

#[derive(Clone)]
struct Op {
    key: String,
    value: Option<String>,
    acked: bool,
}

// One run: 8 writers, ~5 MiB (crosses a flush and several rotations), power
// lost at sync point `crash_at` (0 = never). Returns ops per writer and the
// number of sync points the run reached.
fn crash_run(seed: u64, crash_at: usize) -> (Arc<MemEnv>, Vec<Vec<Op>>, usize) {
    let rig = Rig::new(seed);
    rig.ctl.crash_at.store(crash_at, SeqCst);
    let db = match rig.try_open() {
        Ok(db) => db,
        Err(_) => return (rig.mem.clone(), vec![], rig.ctl.syncs.load(SeqCst)),
    };
    let hs: Vec<_> = (0..8)
        .map(|t| {
            let db = db.clone();
            thread::spawn(move || {
                let mut ops = Vec::new();
                for i in 0..40 {
                    let (key, value) = if i % 7 == 6 {
                        (format!("w{t}-{:02}", i - 1), None)
                    } else {
                        (
                            format!("w{t}-{i:02}"),
                            Some(format!("{t}:{i}:{}", "x".repeat(16 * 1024))),
                        )
                    };
                    let r = match &value {
                        Some(v) => db.put(&key, v),
                        None => db.delete(&key),
                    };
                    let acked = r.is_ok();
                    ops.push(Op { key, value, acked });
                    if !acked {
                        break;
                    }
                }
                ops
            })
        })
        .collect();
    let ops = hs.into_iter().map(|h| h.join().unwrap()).collect();
    drop(db);
    (rig.mem.clone(), ops, rig.ctl.syncs.load(SeqCst))
}

fn verify_crash(mem: &Arc<MemEnv>, ops: &[Vec<Op>], label: &str) {
    mem.crash();
    let rig = Rig::on(mem.clone());
    let db = rig
        .try_open()
        .unwrap_or_else(|e| panic!("{label}: database didn't open after the crash: {e}"));
    for thread_ops in ops {
        // per key: the state after its last acked op, or after the one
        // unacked op that may or may not have landed
        let mut acked: BTreeMap<&str, Option<&str>> = BTreeMap::new();
        let mut maybe: BTreeMap<&str, Option<&str>> = BTreeMap::new();
        for op in thread_ops {
            if op.acked {
                acked.insert(&op.key, op.value.as_deref());
            } else {
                maybe.insert(&op.key, op.value.as_deref());
            }
        }
        let keys: std::collections::BTreeSet<&str> =
            acked.keys().chain(maybe.keys()).copied().collect();
        for key in keys {
            let got = db.get(key).unwrap();
            let ok_acked = acked.get(key).copied().flatten() == got.as_deref()
                && (acked.contains_key(key) || got.is_none());
            let ok_maybe = maybe.get(key).is_some_and(|&m| m == got.as_deref());
            assert!(
                ok_acked || ok_maybe,
                "{label}: {key}: got {:?}, acked {:?}",
                got.map(|g| g.len()),
                acked.get(key).map(|v| v.map(str::len))
            );
        }
    }
    db.put("post-crash", "ok").unwrap();
    drop(db);
    let db = rig.crash().open();
    assert_eq!(db.get("post-crash").unwrap(), Some("ok".into()), "{label}");
}

#[test]
fn qa_crash_at_every_sync_point_with_8_writers() {
    let (mem, ops, total) = crash_run(101, 0);
    let acked: usize = ops.iter().flatten().filter(|o| o.acked).count();
    assert_eq!(acked, 8 * 40);
    verify_crash(&mem, &ops, "no crash");
    eprintln!("calibration: {total} sync points for 320 writes");
    for n in 1..=total + 5 {
        let (mem, ops, _) = crash_run(101, n);
        verify_crash(&mem, &ops, &format!("crash at sync point {n}"));
    }
}

// ------------------------------------------------------- v1 then v2

fn v1_segment(salt: u32, entries: &[(&str, Option<&str>)]) -> Vec<u8> {
    let mut out = header(b"YDBWAL01", salt);
    for &(k, v) in entries {
        out.extend(v1_record(salt, k, v));
    }
    out
}

// v1 segment 0, then group-committed v2 segments, across reopens and a crash
#[test]
fn qa_v1_segment_followed_by_v2_segments() {
    let rig = Rig::new(111);
    drop(rig.open());
    let old = v1_segment(
        0x0BAD_CAFE,
        &[("a", Some("1")), ("b", Some("2")), ("c", None)],
    );
    rig.mem.write_all(&seg(0), &old).unwrap();

    let db = rig.open();
    let (lead, rxs) = pile_up(&rig, &db, 20, |db, i| {
        if i == 0 {
            db.delete("a")
        } else {
            db.put(&format!("n{i:02}"), "v")
        }
    });
    rig.ctl.hold_wal(false);
    wait(&lead, "lead").unwrap().unwrap();
    for rx in &rxs {
        wait(rx, "writer").unwrap().unwrap();
    }
    assert_eq!(
        rig.mem.read_all(&seg(0)).unwrap(),
        old,
        "v1 segment was appended to"
    );
    parse_v2(&rig.mem.read_all(&seg(1)).unwrap());
    drop(db);

    let check = |db: &Engine| {
        assert_eq!(db.get("a").unwrap(), None);
        assert_eq!(db.get("b").unwrap(), Some("2".into()));
        assert_eq!(db.get("c").unwrap(), None);
        for i in 1..20 {
            assert_eq!(db.get(&format!("n{i:02}")).unwrap(), Some("v".into()));
        }
    };
    let rig = rig.crash();
    let db = rig.open();
    check(&db);
    db.put("more", "x").unwrap();
    drop(db);
    let rig = rig.crash();
    let db = rig.open();
    check(&db);
    db.flush().unwrap();
    check(&db);
    drop(db);
    check(&rig.crash().open());
    assert!(
        !rig.mem.exists(&seg(0)),
        "flush should retire the v1 segment"
    );
}

// The newest segment is v1 with a torn last record: replay cuts it back,
// the next write starts a v2 segment, and the cut v1 segment (now not the
// newest) replays cleanly.
#[test]
fn qa_torn_v1_tail_in_the_newest_segment() {
    let full = v1_segment(
        0x1357_9BDF,
        &[("a", Some("1")), ("b", Some("22")), ("c", Some("333"))],
    );
    let good_len = full.len() - v1_record(0x1357_9BDF, "c", Some("333")).len();
    for cut in [good_len + 1, good_len + 10, full.len() - 1] {
        for flip in [false, true] {
            let rig = Rig::new(121);
            drop(rig.open());
            let mut bytes = full.clone();
            if flip {
                let last = bytes.len() - 1;
                bytes[last] ^= 0x01; // c's body: checksum fails
            } else {
                bytes.truncate(cut);
            }
            rig.mem.write_all(&seg(0), &bytes).unwrap();
            let label = if flip {
                "flipped".to_string()
            } else {
                format!("cut at {cut}")
            };

            let db = rig.open();
            assert_eq!(db.get("a").unwrap(), Some("1".into()), "{label}");
            assert_eq!(db.get("b").unwrap(), Some("22".into()), "{label}");
            assert_eq!(db.get("c").unwrap(), None, "{label}");
            assert_eq!(
                rig.mem.read_all(&seg(0)).unwrap(),
                full[..good_len],
                "{label}"
            );
            db.put("d", "4").unwrap();
            drop(db);
            let rig = rig.crash();
            let db = rig
                .try_open()
                .unwrap_or_else(|e| panic!("{label}: refused after v1 cut + v2 write: {e}"));
            assert_eq!(db.get("b").unwrap(), Some("22".into()));
            assert_eq!(db.get("d").unwrap(), Some("4".into()));
            drop(db);
            drop(rig.crash().open());
        }
    }
}

// A torn v1 tail in a segment that is NOT the newest is corruption.
#[test]
fn qa_torn_v1_tail_in_an_older_segment_refuses() {
    let rig = Rig::new(131);
    drop(rig.open());
    let mut old = v1_segment(0x2468_ACE0, &[("a", Some("1")), ("b", Some("2"))]);
    old.truncate(old.len() - 1);
    rig.mem.write_all(&seg(0), &old).unwrap();
    let salt = 0x3579_BDF1;
    let mut v2 = header(b"YDBWAL02", salt);
    v2.extend(frame(salt, &[("x", Some("1")), ("y", Some("2"))]));
    rig.mem.write_all(&seg(1), &v2).unwrap();
    let err = match rig.try_open() {
        Ok(db) => panic!("opened past a torn older segment: {:?}", scan_all(&db)),
        Err(e) => e,
    };
    eprintln!("refused as expected: {err}");
    assert_eq!(rig.mem.read_all(&seg(0)).unwrap(), old);
    assert_eq!(rig.mem.read_all(&seg(1)).unwrap(), v2);
}

// ------------------------------------------------------- backpressure

// #12: once the memtable fills while a flush is still writing, writers wait
// for that flush instead of growing memory. With the flush held inside its
// SSTable fsync, 64 writers must stall after about one more memtable (4 MiB)
// plus one in-flight write each. Group commit must keep that bound: a
// follower in a group that filled the memtable must not keep writing.
#[test]
fn qa_writers_stall_behind_a_held_flush_once_the_memtable_is_full() {
    let rig = Rig::new(141);
    let db = rig.open();
    rig.ctl.hold_sst(true);
    let writers = 64;
    let value = 4096;
    let acked = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hs: Vec<_> = (0..writers)
        .map(|t| {
            let db = db.clone();
            let acked = acked.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                let v = "s".repeat(value);
                let mut i = 0;
                while !stop.load(SeqCst) {
                    db.put(&format!("s{t:02}-{i:06}"), &v).unwrap();
                    acked.fetch_add(1, SeqCst);
                    i += 1;
                }
            })
        })
        .collect();
    // wait for the first flush to hang in its fsync, then for writes to stop
    rig.ctl.wait_for(&rig.ctl.sst_syncs, 1);
    let mut last = usize::MAX;
    let mut stable = 0;
    for _ in 0..600 {
        thread::sleep(Duration::from_millis(50));
        let now = acked.load(SeqCst);
        stable = if now == last { stable + 1 } else { 0 };
        last = now;
        if stable >= 10 {
            break;
        }
    }
    let per_memtable = 4 * 1024 * 1024 / (value + 12);
    let bound = 2 * per_memtable + 2 * writers;
    eprintln!(
        "acked {last} writes ({} MiB) while the flush was held; bound {bound} (stalled: {})",
        (last * value) >> 20,
        stable >= 10
    );
    stop.store(true, SeqCst);
    rig.ctl.hold_sst(false);
    for h in hs {
        h.join().unwrap();
    }
    assert!(stable >= 10, "writers never stalled behind a held flush");
    assert!(
        last <= bound,
        "{last} writes acked behind a held flush, more than {bound}: the memtable grew past its limit"
    );
}
