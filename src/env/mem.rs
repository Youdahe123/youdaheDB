//! An in-memory [`Env`]: files, a virtual clock and a seeded RNG, so engine
//! runs are repeatable from a seed (#71). Groundwork for the simulator in #29.
//!
//! It models what the engine relies on from POSIX:
//! - Handles point at inodes, not names, so they keep working after the file
//!   is renamed or unlinked.
//! - A file's bytes and its directory entry become durable separately:
//!   `sync_all` makes the bytes durable, `sync_dir` makes the parent
//!   directory's entries durable. [`MemEnv::crash`] throws away everything
//!   that wasn't, and releases every lock.
//!
//! Directories themselves are durable as soon as they're created. No fault
//! injection yet; choosing which unsynced state survives is #29's job.
//!
//! The RNG is deterministic per seed only for single-threaded runs: with
//! threads, the order of draws follows the scheduler.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use super::{Env, EnvFile, EnvLock};

#[derive(Default)]
struct Inode {
    data: Vec<u8>,
    durable: Vec<u8>,
}

type InodeRef = Arc<Mutex<Inode>>;

#[derive(Default)]
struct Dir {
    entries: BTreeMap<OsString, InodeRef>,
    durable: BTreeMap<OsString, InodeRef>,
}

#[derive(Default)]
struct State {
    dirs: BTreeMap<PathBuf, Dir>,
    locks: BTreeSet<PathBuf>,
}

pub struct MemEnv {
    state: Arc<Mutex<State>>,
    clock_nanos: AtomicU64,
    rng: AtomicU64,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn not_found(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("{}: no such file or directory", path.display()),
    )
}

// (parent directory, file name), with an empty parent meaning "."
fn split(path: &Path) -> io::Result<(PathBuf, OsString)> {
    let name = path.file_name().ok_or_else(|| not_found(path))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Ok((parent, name.to_os_string()))
}

impl State {
    fn dir(&mut self, parent: &Path, path: &Path) -> io::Result<&mut Dir> {
        self.dirs.get_mut(parent).ok_or_else(|| not_found(path))
    }

    fn lookup(&mut self, path: &Path) -> io::Result<InodeRef> {
        let (parent, name) = split(path)?;
        self.dir(&parent, path)?
            .entries
            .get(&name)
            .cloned()
            .ok_or_else(|| not_found(path))
    }

    fn lookup_or_create(&mut self, path: &Path) -> io::Result<InodeRef> {
        let (parent, name) = split(path)?;
        Ok(self
            .dir(&parent, path)?
            .entries
            .entry(name)
            .or_default()
            .clone())
    }
}

impl MemEnv {
    pub fn new(seed: u64) -> Self {
        let env = MemEnv {
            state: Arc::default(),
            clock_nanos: AtomicU64::new(0),
            rng: AtomicU64::new(seed),
        };
        lock(&env.state)
            .dirs
            .insert(PathBuf::from("."), Dir::default());
        env
    }

    /// Moves the virtual clock forward.
    pub fn advance(&self, by: Duration) {
        self.clock_nanos
            .fetch_add(by.as_nanos() as u64, Ordering::SeqCst);
    }

    /// Simulated power loss: every file keeps only the bytes it last synced,
    /// every directory only the entries it last synced, and every lock is
    /// released. Handles opened before the crash must not be used again.
    pub fn crash(&self) {
        let mut state = lock(&self.state);
        state.locks.clear();
        for dir in state.dirs.values_mut() {
            dir.entries = dir.durable.clone();
            for inode in dir.entries.values() {
                let mut inode = lock(inode);
                inode.data = inode.durable.clone();
            }
        }
    }

    /// Whole contents of a file, for tests.
    pub fn read_all(&self, path: &Path) -> io::Result<Vec<u8>> {
        let inode = lock(&self.state).lookup(path)?;
        let data = lock(&inode).data.clone();
        Ok(data)
    }

    /// Replaces a file's contents durably (entry included), for tests that
    /// plant or damage files.
    pub fn write_all(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        let (parent, name) = split(path)?;
        let mut state = lock(&self.state);
        let inode = state.lookup_or_create(path)?;
        {
            let mut inode = lock(&inode);
            inode.data = bytes.to_vec();
            inode.durable = bytes.to_vec();
        }
        state.dir(&parent, path)?.durable.insert(name, inode);
        Ok(())
    }

    /// Every file and its current bytes, for comparing two runs.
    pub fn image(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let state = lock(&self.state);
        let mut out = BTreeMap::new();
        for (dir, d) in &state.dirs {
            for (name, inode) in &d.entries {
                out.insert(dir.join(name), lock(inode).data.clone());
            }
        }
        out
    }

    fn open(&self, path: &Path, mode: Mode) -> io::Result<Box<dyn EnvFile>> {
        let mut state = lock(&self.state);
        let inode = match mode {
            Mode::Read | Mode::ReadWrite => state.lookup(path)?,
            Mode::Append | Mode::Truncate => state.lookup_or_create(path)?,
        };
        if let Mode::Truncate = mode {
            lock(&inode).data.clear();
        }
        Ok(Box::new(MemFile {
            inode,
            pos: 0,
            mode,
        }))
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Read,
    ReadWrite,
    Append,
    Truncate,
}

struct MemFile {
    inode: InodeRef,
    pos: u64,
    mode: Mode,
}

impl Read for MemFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Mode::Append = self.mode {
            return Err(io::Error::other("file not opened for reading"));
        }
        let inode = lock(&self.inode);
        let start = (self.pos as usize).min(inode.data.len());
        let n = buf.len().min(inode.data.len() - start);
        buf[..n].copy_from_slice(&inode.data[start..start + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Write for MemFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Mode::Read = self.mode {
            return Err(io::Error::other("file not opened for writing"));
        }
        let mut inode = lock(&self.inode);
        if let Mode::Append = self.mode {
            self.pos = inode.data.len() as u64;
        }
        let start = self.pos as usize;
        let end = start + buf.len();
        if inode.data.len() < end {
            inode.data.resize(end, 0);
        }
        inode.data[start..end].copy_from_slice(buf);
        self.pos = end as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for MemFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let len = lock(&self.inode).data.len() as i64;
        let target = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(d) => len + d,
            SeekFrom::Current(d) => self.pos as i64 + d,
        };
        if target < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before start of file",
            ));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}

impl EnvFile for MemFile {
    fn sync_all(&self) -> io::Result<()> {
        let mut inode = lock(&self.inode);
        inode.durable = inode.data.clone();
        Ok(())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        if let Mode::Read = self.mode {
            return Err(io::Error::other("file not opened for writing"));
        }
        lock(&self.inode).data.resize(len as usize, 0);
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(lock(&self.inode).data.len() as u64)
    }
}

struct MemLock {
    state: Arc<Mutex<State>>,
    path: PathBuf,
}

impl EnvLock for MemLock {}

impl Drop for MemLock {
    fn drop(&mut self) {
        lock(&self.state).locks.remove(&self.path);
    }
}

impl Env for MemEnv {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.open(path, Mode::Read)
    }

    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.open(path, Mode::ReadWrite)
    }

    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.open(path, Mode::Append)
    }

    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.open(path, Mode::Truncate)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let (from_parent, from_name) = split(from)?;
        let (to_parent, to_name) = split(to)?;
        let mut state = lock(&self.state);
        state.dir(&to_parent, to)?;
        let inode = state
            .dir(&from_parent, from)?
            .entries
            .remove(&from_name)
            .ok_or_else(|| not_found(from))?;
        state.dir(&to_parent, to)?.entries.insert(to_name, inode);
        Ok(())
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        let (parent, name) = split(path)?;
        lock(&self.state)
            .dir(&parent, path)?
            .entries
            .remove(&name)
            .map(drop)
            .ok_or_else(|| not_found(path))
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        let mut state = lock(&self.state);
        let dir = state.dirs.get_mut(path).ok_or_else(|| not_found(path))?;
        Ok(dir.entries.keys().map(|name| path.join(name)).collect())
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let mut state = lock(&self.state);
        let mut at = Some(path);
        while let Some(p) = at.filter(|p| !p.as_os_str().is_empty()) {
            state.dirs.entry(p.to_path_buf()).or_default();
            at = p.parent();
        }
        Ok(())
    }

    fn exists(&self, path: &Path) -> bool {
        let mut state = lock(&self.state);
        state.dirs.contains_key(path) || state.lookup(path).is_ok()
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        let (parent, _) = split(path)?;
        let mut state = lock(&self.state);
        let dir = state.dir(&parent, path)?;
        dir.durable = dir.entries.clone();
        Ok(())
    }

    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        let mut state = lock(&self.state);
        state.lookup_or_create(path)?;
        if !state.locks.insert(path.to_path_buf()) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{} is locked", path.display()),
            ));
        }
        Ok(Box::new(MemLock {
            state: Arc::clone(&self.state),
            path: path.to_path_buf(),
        }))
    }

    fn now(&self) -> Duration {
        Duration::from_nanos(self.clock_nanos.load(Ordering::SeqCst))
    }

    // splitmix64
    fn next_u64(&self) -> u64 {
        const GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut z = self
            .rng
            .fetch_add(GAMMA, Ordering::SeqCst)
            .wrapping_add(GAMMA);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;

    fn env(seed: u64) -> Arc<MemEnv> {
        let env = Arc::new(MemEnv::new(seed));
        env.create_dir_all(Path::new("db")).unwrap();
        env
    }

    fn as_ref(env: &Arc<MemEnv>) -> crate::env::EnvRef {
        env.clone()
    }

    #[test]
    fn handles_survive_rename_and_unlink() {
        let env = env(1);
        let mut f = env.create_truncate(Path::new("db/a")).unwrap();
        f.write_all(b"hello").unwrap();
        env.rename(Path::new("db/a"), Path::new("db/b")).unwrap();
        f.write_all(b" world").unwrap();
        assert_eq!(env.read_all(Path::new("db/b")).unwrap(), b"hello world");
        env.remove_file(Path::new("db/b")).unwrap();
        f.seek(SeekFrom::Start(0)).unwrap();
        let mut back = Vec::new();
        f.read_to_end(&mut back).unwrap();
        assert_eq!(back, b"hello world");
    }

    #[test]
    fn missing_files_are_not_found_unless_created() {
        let env = env(1);
        for result in [
            env.open_read(Path::new("db/x")).map(drop),
            env.open_rw(Path::new("db/x")).map(drop),
        ] {
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::NotFound);
        }
        assert!(!env.exists(Path::new("db/x")));
        env.open_append(Path::new("db/x")).unwrap();
        assert!(env.exists(Path::new("db/x")));
    }

    #[test]
    fn append_mode_writes_at_the_end_after_set_len() {
        let env = env(1);
        let mut f = env.open_append(Path::new("db/log")).unwrap();
        f.write_all(b"abcdef").unwrap();
        f.set_len(3).unwrap();
        f.write_all(b"XY").unwrap();
        assert_eq!(env.read_all(Path::new("db/log")).unwrap(), b"abcXY");
    }

    #[test]
    fn crash_keeps_only_synced_bytes_and_entries() {
        let env = env(1);
        // entry synced, later bytes not: the file is back at its synced bytes
        let mut g = env.create_truncate(Path::new("db/old")).unwrap();
        g.write_all(b"v1").unwrap();
        g.sync_all().unwrap();
        env.sync_dir(Path::new("db/old")).unwrap();
        g.write_all(b"v2").unwrap();
        // bytes synced, entry not (created after the directory sync): gone
        let f = env.create_truncate(Path::new("db/new")).unwrap();
        f.sync_all().unwrap();
        // renamed over without a directory sync: the old name comes back
        env.rename(Path::new("db/old"), Path::new("db/renamed"))
            .unwrap();
        env.crash();
        assert!(!env.exists(Path::new("db/new")));
        assert!(!env.exists(Path::new("db/renamed")));
        assert_eq!(env.read_all(Path::new("db/old")).unwrap(), b"v1");
    }

    #[test]
    fn lock_is_exclusive_until_dropped_or_crash() {
        let env = env(1);
        let held = env.lock_file(Path::new("db/LOCK")).unwrap();
        let again = env.lock_file(Path::new("db/LOCK")).map(drop);
        assert_eq!(again.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(held);
        let held = env.lock_file(Path::new("db/LOCK")).unwrap();
        env.crash();
        env.lock_file(Path::new("db/LOCK")).unwrap();
        drop(held);
    }

    #[test]
    fn engine_runs_on_memenv_through_flush_compaction_and_reopen() {
        let env = env(7);
        let db = Engine::open_with_env(&as_ref(&env), "db").unwrap();
        for i in 0..3000 {
            db.put(&format!("key{i:05}"), &format!("v{i}")).unwrap();
        }
        for i in (0..3000).step_by(3) {
            db.delete(&format!("key{i:05}")).unwrap();
        }
        db.flush().unwrap();
        db.compact().unwrap();
        drop(db);

        let db = Engine::open_with_env(&as_ref(&env), "db").unwrap();
        for i in 0..3000 {
            let want = (i % 3 != 0).then(|| format!("v{i}"));
            assert_eq!(db.get(&format!("key{i:05}")).unwrap(), want, "key{i:05}");
        }
    }

    #[test]
    fn acked_writes_survive_a_simulated_crash() {
        let env = env(7);
        let db = Engine::open_with_env(&as_ref(&env), "db").unwrap();
        for i in 0..500 {
            db.put(&format!("k{i}"), "v").unwrap();
            if i == 250 {
                db.flush().unwrap();
            }
        }
        drop(db);
        env.crash();
        let db = Engine::open_with_env(&as_ref(&env), "db").unwrap();
        for i in 0..500 {
            assert_eq!(db.get(&format!("k{i}")).unwrap().as_deref(), Some("v"));
        }
    }

    #[test]
    fn second_open_of_a_directory_is_refused() {
        let env = env(7);
        let _db = Engine::open_with_env(&as_ref(&env), "db").unwrap();
        let again = Engine::open_with_env(&as_ref(&env), "db").map(drop);
        assert_eq!(again.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn stale_manifest_tmp_does_not_block_open() {
        let env = env(7);
        let db = Engine::open_with_env(&as_ref(&env), "db").unwrap();
        db.put("a", "1").unwrap();
        drop(db);
        env.write_all(Path::new("db/MANIFEST.tmp"), b"half a rewrite")
            .unwrap();
        let db = Engine::open_with_env(&as_ref(&env), "db").unwrap();
        assert_eq!(db.get("a").unwrap().as_deref(), Some("1"));
        assert!(!env.exists(Path::new("db/MANIFEST.tmp")));
    }

    fn run(seed: u64) -> BTreeMap<PathBuf, Vec<u8>> {
        let env = env(seed);
        let db = Engine::open_with_env(&as_ref(&env), "db").unwrap();
        for i in 0..2000 {
            db.put(&format!("key{i:05}"), &format!("v{i}")).unwrap();
        }
        db.flush().unwrap();
        db.compact().unwrap();
        drop(db);
        env.image()
    }

    #[test]
    fn same_seed_same_bytes() {
        assert_eq!(run(42), run(42));
        assert_ne!(run(42), run(43), "salts should come from the seed");
    }
}
