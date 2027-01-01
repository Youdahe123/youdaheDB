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
//! Directories themselves are durable as soon as they're created. Choosing
//! which unsynced state survives is #29's job.
//!
//! Two disk faults can be injected (#211): a sync that fails
//! ([`MemEnv::fail_sync`]) and a full disk ([`MemEnv::set_full`]).
//!
//! The RNG is deterministic per seed only for single-threaded runs: with
//! threads, the order of draws follows the scheduler.
//!
//! A crash always takes the pessimistic outcome: every unsynced byte and entry
//! is lost, and no write tears. Choosing which unsynced state survives (a torn
//! tail, an unsynced rename that sticks) is left to #29.
#![warn(clippy::disallowed_methods, clippy::disallowed_types)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::log::Logger;

use super::{Env, EnvFile, EnvLock, EnvThread, ThreadBody};

#[derive(Default)]
struct Inode {
    data: Vec<u8>,
    durable: Vec<u8>,
    // the byte ranges written since the last sync, failed or not: all that
    // the next sync stores
    dirty: Vec<(usize, usize)>,
}

impl Inode {
    fn mark_dirty(&mut self, start: usize, end: usize) {
        match self.dirty.last_mut() {
            Some(last) if last.1 == start => last.1 = end,
            _ if start < end => self.dirty.push((start, end)),
            _ => {}
        }
    }

    fn resize(&mut self, len: usize) {
        let old = self.data.len();
        self.data.resize(len, 0);
        self.mark_dirty(old, len.max(old));
    }

    fn sync(&mut self) {
        let len = self.data.len();
        self.durable.resize(len, 0);
        for (start, end) in std::mem::take(&mut self.dirty) {
            let (start, end) = (start.min(len), end.min(len));
            self.durable[start..end].copy_from_slice(&self.data[start..end]);
        }
    }

    // The kernel marks the pages clean although they never reached the disk,
    // so no later sync stores them.
    fn fail_sync(&mut self, after: FailedSync) {
        self.dirty.clear();
        if let FailedSync::Reverts = after {
            self.data = self.durable.clone();
        }
    }
}

/// What a file reads as after its sync failed, until the next power loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailedSync {
    /// The bytes that were lost are still readable (ext4, XFS).
    StaysReadable,
    /// The file goes back to what the disk holds (Btrfs).
    Reverts,
}

#[derive(Default)]
struct Faults {
    // the sync that fails, counted down to 1; 0 is none
    sync: Mutex<Option<(u64, FailedSync)>>,
    full: std::sync::atomic::AtomicBool,
}

impl Faults {
    // how the sync starting now fails, if it does
    fn sync_fails(&self) -> Option<FailedSync> {
        let mut plan = lock(&self.sync);
        let (nth, after) = (*plan)?;
        *plan = (nth > 1).then_some((nth - 1, after));
        (nth == 1).then_some(after)
    }

    fn check_space(&self) -> io::Result<()> {
        if self.full.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "no space left on device (simulated)",
            ));
        }
        Ok(())
    }
}

fn sync_failed() -> io::Error {
    io::Error::other("input/output error (simulated)")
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
    // path -> the crash epoch the lock was taken in
    locks: BTreeMap<PathBuf, u64>,
    // bumped by every crash; handles and locks from an older epoch are dead
    epoch: u64,
    // every path given to sync_dir that worked, for tests of what was synced
    // (this disk makes new folders durable at once; a real one may not)
    #[cfg(test)]
    dir_syncs: Vec<PathBuf>,
}

pub struct MemEnv {
    state: Arc<Mutex<State>>,
    clock_nanos: AtomicU64,
    rng: AtomicU64,
    logger: Logger,
    faults: Arc<Faults>,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

thread_local! {
    // the crash epoch a thread started with `MemEnv::spawn` belongs to: its
    // process "died" in any later crash, so it is fenced off from the disk
    static THREAD_EPOCH: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn crashed() -> io::Error {
    io::Error::other("this thread's process was lost in a simulated crash")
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
            logger: Logger::stderr(),
            faults: Arc::default(),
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

    /// Makes the `nth` sync from now (1 is the next), of a file or a
    /// directory, fail once. The file's unsynced bytes are then lost for good,
    /// even though a retry succeeds. A directory's entries stay unsynced, and
    /// a later sync does store them.
    pub fn fail_sync(&self, nth: u64, after: FailedSync) {
        *lock(&self.faults.sync) = Some((nth, after));
    }

    /// Cancels a planned failure. True if it hadn't happened yet.
    pub fn clear_fail_sync(&self) -> bool {
        lock(&self.faults.sync).take().is_some()
    }

    /// While the disk is full every write to a file fails. Syncs, renames and
    /// deletes still work.
    pub fn set_full(&self, full: bool) {
        self.faults.full.store(full, Ordering::SeqCst);
    }

    /// Simulated power loss: every file keeps only the bytes it last synced,
    /// every directory only the entries it last synced, and every lock is
    /// released. Handles opened before the crash must not be used again.
    pub fn crash(&self) {
        let mut state = lock(&self.state);
        state.epoch += 1;
        state.locks.clear();
        // Fresh inodes for everything that survives: handles opened before the
        // crash keep pointing at the old ones, so a process that "died" can't
        // write into the recovered files.
        let mut fresh: BTreeMap<usize, InodeRef> = BTreeMap::new();
        for dir in state.dirs.values_mut() {
            for inode in dir.durable.values_mut() {
                let new = fresh
                    .entry(Arc::as_ptr(inode) as usize)
                    .or_insert_with(|| {
                        let bytes = lock(inode).durable.clone();
                        Arc::new(Mutex::new(Inode {
                            data: bytes.clone(),
                            durable: bytes,
                            dirty: Vec::new(),
                        }))
                    })
                    .clone();
                *inode = new;
            }
            dir.entries = dir.durable.clone();
        }
    }

    /// Whole contents of a file, for tests.
    #[cfg(test)]
    pub(crate) fn take_dir_syncs(&self) -> Vec<PathBuf> {
        std::mem::take(&mut lock(&self.state).dir_syncs)
    }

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
            inode.dirty.clear();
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

    // The state, unless the calling thread belongs to a process lost in an
    // earlier crash. Without this, an engine's background thread that outlived
    // a crash() could delete or rename files in the recovered namespace.
    fn live(&self) -> io::Result<MutexGuard<'_, State>> {
        let state = lock(&self.state);
        match THREAD_EPOCH.with(|e| e.get()) {
            Some(epoch) if epoch != state.epoch => Err(crashed()),
            _ => Ok(state),
        }
    }

    fn open(&self, path: &Path, mode: Mode) -> io::Result<Box<dyn EnvFile>> {
        let mut state = self.live()?;
        let inode = match mode {
            Mode::Read | Mode::ReadWrite => state.lookup(path)?,
            Mode::Append | Mode::Truncate => state.lookup_or_create(path)?,
        };
        if let Mode::Truncate = mode {
            let mut inode = lock(&inode);
            inode.data.clear();
            inode.dirty.clear();
        }
        Ok(Box::new(MemFile {
            inode,
            pos: 0,
            mode,
            faults: self.faults.clone(),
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
    faults: Arc<Faults>,
}

impl Read for MemFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Mode::Append | Mode::Truncate = self.mode {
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
        self.faults.check_space()?;
        let mut inode = lock(&self.inode);
        if let Mode::Append = self.mode {
            self.pos = inode.data.len() as u64;
        }
        let start = self.pos as usize;
        let end = start + buf.len();
        if inode.data.len() < end {
            inode.resize(end);
        }
        inode.data[start..end].copy_from_slice(buf);
        inode.mark_dirty(start, end);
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
        if let Some(after) = self.faults.sync_fails() {
            inode.fail_sync(after);
            return Err(sync_failed());
        }
        inode.sync();
        Ok(())
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        if let Mode::Read = self.mode {
            return Err(io::Error::other("file not opened for writing"));
        }
        lock(&self.inode).resize(len as usize);
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(lock(&self.inode).data.len() as u64)
    }
}

struct MemLock {
    state: Arc<Mutex<State>>,
    path: PathBuf,
    epoch: u64,
}

impl EnvLock for MemLock {}

impl Drop for MemLock {
    fn drop(&mut self) {
        // a lock from before a crash was already released by it; dropping it
        // now must not release whoever took the lock since
        let mut state = lock(&self.state);
        if state.locks.get(&self.path) == Some(&self.epoch) {
            state.locks.remove(&self.path);
        }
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
        let mut state = self.live()?;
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
        self.live()?
            .dir(&parent, path)?
            .entries
            .remove(&name)
            .map(drop)
            .ok_or_else(|| not_found(path))
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        let mut state = self.live()?;
        let dir = state.dirs.get_mut(path).ok_or_else(|| not_found(path))?;
        let mut names: Vec<PathBuf> = dir.entries.keys().map(|name| path.join(name)).collect();
        drop(state);
        // real directories list in no particular order; shuffle (seeded) so
        // code that depends on the order fails here too
        for i in (1..names.len()).rev() {
            names.swap(i, (self.next_u64() % (i as u64 + 1)) as usize);
        }
        Ok(names)
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        let mut state = self.live()?;
        let mut at = Some(path);
        while let Some(p) = at.filter(|p| !p.as_os_str().is_empty()) {
            state.dirs.entry(p.to_path_buf()).or_default();
            at = p.parent();
        }
        Ok(())
    }

    // it holds nothing but plain files, and has no links
    fn is_plain_file(&self, _path: &Path) -> io::Result<bool> {
        Ok(true)
    }
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        Ok(path.to_path_buf())
    }
    fn exists(&self, path: &Path) -> bool {
        let Ok(mut state) = self.live() else {
            return false;
        };
        state.dirs.contains_key(path) || state.lookup(path).is_ok()
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        let (parent, _) = split(path)?;
        let mut state = self.live()?;
        let dir = state.dir(&parent, path)?;
        if self.faults.sync_fails().is_some() {
            return Err(sync_failed());
        }
        dir.durable = dir.entries.clone();
        #[cfg(test)]
        state.dir_syncs.push(path.to_path_buf());
        Ok(())
    }

    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        let mut state = self.live()?;
        state.lookup_or_create(path)?;
        let epoch = state.epoch;
        if state.locks.contains_key(path) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{} is locked", path.display()),
            ));
        }
        state.locks.insert(path.to_path_buf(), epoch);
        Ok(Box::new(MemLock {
            state: Arc::clone(&self.state),
            path: path.to_path_buf(),
            epoch,
        }))
    }

    fn now(&self) -> Duration {
        Duration::from_nanos(self.clock_nanos.load(Ordering::SeqCst))
    }

    fn logger(&self) -> &Logger {
        &self.logger
    }

    // virtual time: the clock jumps, then the thread yields so others run
    fn sleep(&self, d: Duration) {
        self.advance(d);
        std::thread::yield_now();
    }

    // no simulated network yet (#29): the server can't run on MemEnv
    fn listen(&self, _addr: std::net::SocketAddr) -> io::Result<Box<dyn super::EnvListener>> {
        Err(super::no_network())
    }

    fn connect(
        &self,
        _addr: std::net::SocketAddr,
        _timeout: Duration,
    ) -> io::Result<Box<dyn super::EnvStream>> {
        Err(super::no_network())
    }

    // NOT secure: derived from the seed, so runs are reproducible
    fn fill_secure_random(&self, buf: &mut [u8]) -> io::Result<()> {
        for chunk in buf.chunks_mut(8) {
            let r = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&r[..chunk.len()]);
        }
        Ok(())
    }

    fn create_private(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        if self.exists(path) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists", path.display()),
            ));
        }
        self.open(path, Mode::Truncate)
    }

    // the simulated filesystem has no permissions
    fn is_private(&self, path: &Path) -> io::Result<bool> {
        if self.exists(path) {
            Ok(true)
        } else {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                path.display().to_string(),
            ))
        }
    }

    // Real threads for now (deterministic scheduling is #29), each tagged with
    // the current crash epoch so a crash fences it off.
    fn spawn(&self, name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
        let epoch = lock(&self.state).epoch;
        super::spawn_os_thread(
            name,
            Box::new(move || {
                THREAD_EPOCH.with(|e| e.set(Some(epoch)));
                body()
            }),
        )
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

    // #16: a thread spawned before a crash belongs to the dead process; its
    // path operations must fail, or it could delete or rename recovered files
    #[test]
    #[allow(clippy::disallowed_types)]
    fn threads_from_before_a_crash_are_fenced_off() {
        let env = env(16);
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let mem = env.clone();
        let zombie = env
            .spawn(
                "zombie",
                Box::new(move || {
                    wait.recv().unwrap();
                    assert!(mem.create_truncate(Path::new("db/z")).is_err());
                    assert!(mem.remove_file(Path::new("db/keep")).is_err());
                    assert!(mem
                        .rename(Path::new("db/keep"), Path::new("db/moved"))
                        .is_err());
                    assert!(!mem.exists(Path::new("db/keep")));
                }),
            )
            .unwrap();
        env.crash();
        env.create_truncate(Path::new("db/keep")).unwrap();
        go.send(()).unwrap();
        zombie.join().unwrap();
        assert!(env.exists(Path::new("db/keep")));
        assert!(!env.exists(Path::new("db/z")));
        // a thread spawned after the crash is live
        let mem = env.clone();
        env.spawn(
            "fresh",
            Box::new(move || mem.remove_file(Path::new("db/keep")).unwrap()),
        )
        .unwrap()
        .join()
        .unwrap();
        assert!(!env.exists(Path::new("db/keep")));
    }

    #[test]
    fn handles_survive_rename_and_unlink() {
        let env = env(1);
        env.create_truncate(Path::new("db/a"))
            .unwrap()
            .write_all(b"hello")
            .unwrap();
        let mut f = env.open_rw(Path::new("db/a")).unwrap();
        env.rename(Path::new("db/a"), Path::new("db/b")).unwrap();
        f.seek(SeekFrom::End(0)).unwrap();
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

    // ---------------------------------------------------------------------
    // QA (#71): adversarial tests against MemEnv and the engine on MemEnv
    // ---------------------------------------------------------------------

    fn qa_rng(state: &mut u64) -> u64 {
        *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    use crate::env::dying::{Dying, DyingEnv};

    const QA_KEYS: u64 = 40;

    /// Acked state of every key, plus the one op that was in flight when the
    /// process died (its outcome is allowed to go either way).
    #[derive(Default, Clone)]
    struct Model {
        acked: BTreeMap<String, Option<String>>,
        inflight: Option<(String, Option<String>)>,
    }

    /// Runs `steps` seeded operations; stops at the first error (= death).
    /// Returns true if it ran to completion.
    fn qa_workload(db: &Engine, rng: &mut u64, steps: u64, tag: &str, model: &mut Model) -> bool {
        qa_workload_with(db, rng, steps, tag, model, false)
    }

    // `settle`: wait for the background flush and compaction a flush or
    // compact() sets off (#16, #17) before the next step, so the order of
    // file operations, and so a dying env's cut-off point, is the same on
    // every run
    fn qa_workload_with(
        db: &Engine,
        rng: &mut u64,
        steps: u64,
        tag: &str,
        model: &mut Model,
        settle: bool,
    ) -> bool {
        for step in 0..steps {
            let r = qa_rng(rng);
            let key = format!("k{:03}", r % QA_KEYS);
            let res = match (r >> 32) % 100 {
                0..=59 => {
                    let v = format!("{tag}-{step}-{}", r >> 48);
                    model.inflight = Some((key.clone(), Some(v.clone())));
                    db.put(&key, &v)
                }
                60..=84 => {
                    model.inflight = Some((key.clone(), None));
                    db.delete(&key)
                }
                85..=95 => {
                    model.inflight = None;
                    db.flush()
                }
                _ => {
                    model.inflight = None;
                    db.compact()
                }
            };
            if settle {
                db.wait_for_background();
            }
            if res.is_err() {
                return false;
            }
            if let Some((k, v)) = model.inflight.take() {
                model.acked.insert(k, v);
            }
        }
        true
    }

    /// Reopens on the plain MemEnv and checks every acked write. Resolves the
    /// in-flight op into the model from what actually survived.
    fn qa_verify(env: &Arc<MemEnv>, model: &mut Model, ctx: &str) -> Engine {
        let db = Engine::open_with_env(&as_ref(env), "db")
            .unwrap_or_else(|e| panic!("{ctx}: reopen failed: {e}"));
        for i in 0..QA_KEYS {
            let key = format!("k{i:03}");
            let got = db.get(&key).unwrap();
            let want = model.acked.get(&key).cloned().flatten();
            match &model.inflight {
                Some((k, v)) if *k == key => {
                    assert!(
                        got == want || got == *v,
                        "{ctx}: {key} = {got:?}, want acked {want:?} or in-flight {v:?}"
                    );
                    model.acked.insert(key.clone(), got.clone());
                }
                _ => assert_eq!(got, want, "{ctx}: acked write to {key} lost"),
            }
        }
        model.inflight = None;
        // the scan must agree with point reads: no resurrected keys
        let scan = db.scan().unwrap();
        let live: Vec<(String, String)> = scan.iter().unwrap().map(|e| e.unwrap()).collect();
        drop(scan);
        let want: Vec<(String, String)> = model
            .acked
            .iter()
            .filter_map(|(k, v)| v.clone().map(|v| (k.clone(), v)))
            .collect();
        assert_eq!(live, want, "{ctx}: scan disagrees with the acked model");
        db
    }

    fn qa_count_ticks(seed: u64, steps: u64) -> u64 {
        let mem = env(seed);
        let dying = Dying::new(&mem, u64::MAX);
        let envref: crate::env::EnvRef = Arc::new(DyingEnv(dying.clone()));
        let db = Engine::open_with_env(&envref, "db").unwrap();
        let mut rng = seed;
        assert!(qa_workload(
            &db,
            &mut rng,
            steps,
            "w",
            &mut Model::default()
        ));
        drop(db);
        dying.ticks.load(Ordering::SeqCst)
    }

    /// Kills the process before every single mutating env op of a workload
    /// with puts, deletes, flushes (WAL rotation, sst write+rename, manifest
    /// append) and compactions, then reopens and checks every acked write.
    #[test]
    fn qa_crash_at_every_op_keeps_every_acked_write() {
        let seed = 0xC0FFEE;
        let steps = 160;
        let total = qa_count_ticks(seed, steps);
        assert!(total > 100, "workload too small: {total} ops");
        for budget in 0..=total {
            let mem = env(seed);
            let dying = Dying::new(&mem, budget);
            let envref: crate::env::EnvRef = Arc::new(DyingEnv(dying.clone()));
            let mut model = Model::default();
            let mut rng = seed;
            match Engine::open_with_env(&envref, "db") {
                Ok(db) => {
                    qa_workload(&db, &mut rng, steps, "w", &mut model);
                    drop(db);
                }
                Err(_) => assert!(dying.dead.load(Ordering::SeqCst)),
            }
            if !dying.dead.load(Ordering::SeqCst) {
                mem.crash();
            }
            let ctx = format!("crash before op {budget}/{total}");
            let db = qa_verify(&mem, &mut model, &ctx);
            // and the reopened database keeps working and survives another crash
            assert!(qa_workload(&db, &mut rng, 30, "after", &mut model), "{ctx}");
            drop(db);
            mem.crash();
            drop(qa_verify(&mem, &mut model, &format!("{ctx}, second crash")));
        }
    }

    /// Crash during the open itself (manifest rewrite, garbage removal, wal
    /// creation) of a directory that already has state.
    #[test]
    fn qa_crash_at_every_op_of_reopen() {
        let seed = 99;
        let mem = env(seed);
        let mut model = Model::default();
        let mut rng = seed;
        {
            let db = Engine::open_with_env(&as_ref(&mem), "db").unwrap();
            assert!(qa_workload(&db, &mut rng, 200, "pre", &mut model));
        }
        mem.crash();
        let base: BTreeMap<PathBuf, Vec<u8>> = mem.image();
        for budget in 0..200 {
            let mem2 = env(seed);
            for (p, bytes) in &base {
                mem2.write_all(p, bytes).unwrap();
            }
            let dying = Dying::new(&mem2, budget);
            let envref: crate::env::EnvRef = Arc::new(DyingEnv(dying.clone()));
            let opened = Engine::open_with_env(&envref, "db");
            let finished = !dying.dead.load(Ordering::SeqCst);
            drop(opened);
            mem2.crash();
            let mut m = model.clone();
            drop(qa_verify(
                &mem2,
                &mut m,
                &format!("crash before open op {budget}"),
            ));
            if finished {
                break;
            }
        }
    }

    /// Repeated crash/reopen cycles on one directory with a seeded workload
    /// and a random crash point each cycle.
    #[test]
    fn qa_repeated_crash_cycles_keep_acked_writes() {
        for seed in [1u64, 2, 3, 0xDEAD_BEEF] {
            let mem = env(seed);
            let mut model = Model::default();
            let mut rng = seed;
            let mut picker = seed ^ 0x5555;
            for cycle in 0..40 {
                let budget = qa_rng(&mut picker) % 400;
                let dying = Dying::new(&mem, budget);
                let envref: crate::env::EnvRef = Arc::new(DyingEnv(dying.clone()));
                if let Ok(db) = Engine::open_with_env(&envref, "db") {
                    qa_workload(&db, &mut rng, 120, &format!("c{cycle}"), &mut model);
                }
                if !dying.dead.load(Ordering::SeqCst) {
                    mem.crash();
                }
                let ctx = format!("seed {seed} cycle {cycle} budget {budget}");
                drop(qa_verify(&mem, &mut model, &ctx));
                mem.crash();
            }
        }
    }

    /// Crash right after a manual compaction (no dir sync of the removals),
    /// reopen: data intact, garbage gone, no tmp files left.
    #[test]
    fn qa_crash_after_compaction_reopens_clean() {
        let mem = env(5);
        let mut model = Model::default();
        let mut rng = 5;
        let db = Engine::open_with_env(&as_ref(&mem), "db").unwrap();
        for _ in 0..6 {
            assert!(qa_workload(&db, &mut rng, 50, "x", &mut model));
            db.flush().unwrap();
        }
        assert!(db.sstable_count().unwrap() >= 2);
        db.compact().unwrap();
        assert_eq!(db.sstable_count().unwrap(), 1);
        drop(db);
        mem.crash();
        let db = qa_verify(&mem, &mut model, "after compaction");
        assert_eq!(db.sstable_count().unwrap(), 1);
        drop(db);
        let names: Vec<String> = mem
            .image()
            .keys()
            .map(|p| p.display().to_string())
            .collect();
        let ssts = names.iter().filter(|n| n.ends_with(".sst")).count();
        assert_eq!(ssts, 1, "compaction inputs left behind: {names:?}");
        assert!(
            !names.iter().any(|n| n.ends_with(".tmp")),
            "tmp left: {names:?}"
        );
    }

    fn newest_wal(mem: &MemEnv) -> PathBuf {
        mem.image()
            .keys()
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("wal-") && n.ends_with(".log"))
            })
            .max()
            .cloned()
            .expect("a wal segment")
    }

    /// A torn last record (half written, then power loss) planted with
    /// MemEnv::write_all: reopen drops just that record, keeps the rest, and
    /// writes after the reopen survive the next crash.
    #[test]
    fn qa_torn_wal_tail_is_cut_and_later_writes_survive() {
        for cut in [1usize, 2, 5, 9, 13, 20] {
            let mem = env(11);
            let db = Engine::open_with_env(&as_ref(&mem), "db").unwrap();
            for i in 0..10 {
                db.put(&format!("a{i}"), "v").unwrap();
            }
            drop(db);
            let wal = newest_wal(&mem);
            let before = mem.read_all(&wal).unwrap().len();
            let db = Engine::open_with_env(&as_ref(&mem), "db").unwrap();
            db.put("torn", "half-a-record-value").unwrap();
            drop(db);
            assert_eq!(newest_wal(&mem), wal, "test assumes no rotation");
            let full = mem.read_all(&wal).unwrap();
            assert!(full.len() > before + cut);
            mem.write_all(&wal, &full[..before + cut]).unwrap();
            mem.crash();

            let db = Engine::open_with_env(&as_ref(&mem), "db")
                .unwrap_or_else(|e| panic!("cut {cut}: torn tail refused: {e}"));
            for i in 0..10 {
                assert_eq!(db.get(&format!("a{i}")).unwrap().as_deref(), Some("v"));
            }
            assert_eq!(db.get("torn").unwrap(), None, "cut {cut}");
            db.put("after", "1").unwrap();
            drop(db);
            mem.crash();
            let db = Engine::open_with_env(&as_ref(&mem), "db")
                .unwrap_or_else(|e| panic!("cut {cut}: second reopen failed: {e}"));
            assert_eq!(db.get("after").unwrap().as_deref(), Some("1"), "cut {cut}");
            assert_eq!(db.get("a9").unwrap().as_deref(), Some("v"));
        }
    }

    /// Garbage (not a prefix of a record) appended to the newest segment is
    /// also a torn tail as far as replay can tell: acked data must survive.
    #[test]
    fn qa_garbage_wal_tail_does_not_lose_acked_writes() {
        for junk in [
            vec![0u8; 7],
            vec![0xFF; 64],
            b"not a record at all".to_vec(),
        ] {
            let mem = env(12);
            let db = Engine::open_with_env(&as_ref(&mem), "db").unwrap();
            for i in 0..10 {
                db.put(&format!("a{i}"), "v").unwrap();
            }
            drop(db);
            let wal = newest_wal(&mem);
            let mut bytes = mem.read_all(&wal).unwrap();
            bytes.extend_from_slice(&junk);
            mem.write_all(&wal, &bytes).unwrap();
            let db = Engine::open_with_env(&as_ref(&mem), "db")
                .unwrap_or_else(|e| panic!("junk {junk:?}: refused: {e}"));
            for i in 0..10 {
                assert_eq!(db.get(&format!("a{i}")).unwrap().as_deref(), Some("v"));
            }
        }
    }

    /// Damage in the middle of the newest segment with intact records after
    /// it is corruption, not a torn tail: open must refuse, not drop acked
    /// writes, and must leave the file untouched.
    #[test]
    fn qa_mid_wal_damage_is_refused_and_file_untouched() {
        let mem = env(13);
        let db = Engine::open_with_env(&as_ref(&mem), "db").unwrap();
        for i in 0..10 {
            db.put(&format!("a{i}"), "value-value-value").unwrap();
        }
        drop(db);
        let wal = newest_wal(&mem);
        let mut bytes = mem.read_all(&wal).unwrap();
        let mid = bytes.len() / 3;
        bytes[mid] ^= 0x40;
        mem.write_all(&wal, &bytes).unwrap();
        let res = Engine::open_with_env(&as_ref(&mem), "db").map(drop);
        assert!(res.is_err(), "mid-log corruption was silently accepted");
        assert_eq!(
            mem.read_all(&wal).unwrap(),
            bytes,
            "refused open changed the wal"
        );
    }

    /// Leftover sst-N.sst.tmp files (flush that died before the rename),
    /// including one at the id the next flush will use: reopen deletes them,
    /// and flushing afterwards works and survives a crash.
    #[test]
    fn qa_leftover_sst_tmp_is_removed_and_next_flush_works() {
        let mem = env(21);
        let db = Engine::open_with_env(&as_ref(&mem), "db").unwrap();
        for i in 0..50 {
            db.put(&format!("k{i:03}"), "one").unwrap();
        }
        db.flush().unwrap();
        for i in 0..50 {
            db.put(&format!("k{i:03}"), "two").unwrap();
        }
        drop(db);
        let real: Vec<PathBuf> = mem
            .image()
            .keys()
            .filter(|p| p.extension().is_some_and(|e| e == "sst"))
            .cloned()
            .collect();
        assert_eq!(real.len(), 1);
        let copy = mem.read_all(&real[0]).unwrap();
        for id in 0..4 {
            let tmp = PathBuf::from(format!("db/sst-{id:06}.sst.tmp"));
            let bytes = if id % 2 == 0 {
                copy.clone()
            } else {
                b"garbage".to_vec()
            };
            mem.write_all(&tmp, &bytes).unwrap();
        }
        mem.write_all(Path::new("db/sst-.tmp"), b"x").unwrap();
        mem.crash();
        let db = Engine::open_with_env(&as_ref(&mem), "db").unwrap();
        for i in 0..50 {
            assert_eq!(db.get(&format!("k{i:03}")).unwrap().as_deref(), Some("two"));
        }
        db.flush().unwrap();
        db.put("k000", "three").unwrap();
        db.flush().unwrap();
        drop(db);
        mem.crash();
        let leftovers: Vec<PathBuf> = mem
            .image()
            .keys()
            .filter(|p| p.to_string_lossy().ends_with(".tmp"))
            .cloned()
            .collect();
        let db = Engine::open_with_env(&as_ref(&mem), "db").unwrap();
        assert_eq!(db.get("k000").unwrap().as_deref(), Some("three"));
        assert_eq!(db.get("k049").unwrap().as_deref(), Some("two"));
        drop(db);
        let after: Vec<PathBuf> = mem
            .image()
            .keys()
            .filter(|p| p.to_string_lossy().ends_with(".tmp"))
            .cloned()
            .collect();
        assert!(
            after.is_empty(),
            "tmp files survive reopen: {after:?} (before: {leftovers:?})"
        );
    }

    type QaImage = BTreeMap<PathBuf, Vec<u8>>;

    fn qa_seeded_run(seed: u64) -> (QaImage, Vec<(String, String)>) {
        let mem = env(seed);
        let mut model = Model::default();
        let mut rng = seed;
        let mut picker = seed ^ 0xAAAA;
        for cycle in 0..8 {
            let budget = qa_rng(&mut picker) % 300;
            let dying = Dying::new(&mem, budget);
            let envref: crate::env::EnvRef = Arc::new(DyingEnv(dying.clone()));
            if let Ok(db) = Engine::open_with_env(&envref, "db") {
                db.wait_for_background();
                qa_workload_with(&db, &mut rng, 100, &format!("c{cycle}"), &mut model, true);
                db.wait_for_background();
            }
            if !dying.dead.load(Ordering::SeqCst) {
                mem.crash();
            }
            // verify's open may start a compaction: let it finish, or where
            // the drop cancels it would vary from run to run
            qa_verify(&mem, &mut model, "determinism").wait_for_background();
        }
        let db = Engine::open_with_env(&as_ref(&mem), "db").unwrap();
        db.wait_for_background();
        let scan = db.scan().unwrap();
        let rows = scan.iter().unwrap().map(|e| e.unwrap()).collect();
        drop(scan);
        drop(db);
        (mem.image(), rows)
    }

    /// Same seed through crashes, flushes, compactions and reopens gives
    /// byte-identical files; a different seed gives different bytes.
    #[test]
    fn qa_same_seed_same_image_through_crash_cycles() {
        let a = qa_seeded_run(77);
        let b = qa_seeded_run(77);
        assert_eq!(
            a.0.keys().collect::<Vec<_>>(),
            b.0.keys().collect::<Vec<_>>()
        );
        assert!(a.0 == b.0, "same seed, different bytes");
        assert_eq!(a.1, b.1);
        let c = qa_seeded_run(78);
        assert!(a.0 != c.0, "different seeds produced identical images");
    }

    /// The RNG is a real splitmix64 stream: no repeats in a long prefix, and
    /// two MemEnvs with the same seed agree draw for draw.
    #[test]
    fn qa_rng_is_seeded_and_does_not_repeat_early() {
        let a = MemEnv::new(0);
        let b = MemEnv::new(0);
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..10_000 {
            let x = a.next_u64();
            assert_eq!(x, b.next_u64());
            assert!(seen.insert(x), "splitmix64 repeated within 10k draws");
        }
        // reference value for splitmix64(seed = 0), first output
        assert_eq!(MemEnv::new(0).next_u64(), 0xE220_A839_7B1D_CDAF);
    }

    #[test]
    fn qa_clock_is_virtual_and_monotonic() {
        let e = MemEnv::new(1);
        assert_eq!(e.now(), Duration::ZERO);
        e.advance(Duration::from_millis(5));
        e.advance(Duration::from_nanos(1));
        assert_eq!(e.now(), Duration::from_nanos(5_000_001));
        e.crash();
        assert_eq!(
            e.now(),
            Duration::from_nanos(5_000_001),
            "crash moved the clock"
        );
    }

    /// A lock handle from before the crash, dropped after someone else has
    /// re-taken the lock, must not release the new holder's lock. (Engines
    /// alive at crash time get dropped by tests after a reopen.)
    #[test]
    fn qa_stale_lock_drop_after_crash_does_not_release_new_holder() {
        let env = env(1);
        let stale = env.lock_file(Path::new("db/LOCK")).unwrap();
        env.crash();
        let _fresh = env.lock_file(Path::new("db/LOCK")).unwrap();
        drop(stale);
        let third = env.lock_file(Path::new("db/LOCK")).map(drop);
        assert_eq!(
            third.map_err(|e| e.kind()),
            Err(io::ErrorKind::WouldBlock),
            "dropping a pre-crash lock released the post-crash holder's lock"
        );
    }

    /// Same thing at engine level: an Engine alive across crash() is dropped
    /// after the reopen; a third open must still be refused.
    #[test]
    fn qa_stale_engine_drop_after_crash_keeps_new_engine_exclusive() {
        let env = env(1);
        let old = Engine::open_with_env(&as_ref(&env), "db").unwrap();
        old.put("a", "1").unwrap();
        env.crash();
        let new = Engine::open_with_env(&as_ref(&env), "db").unwrap();
        drop(old);
        let third = Engine::open_with_env(&as_ref(&env), "db").map(drop);
        assert_eq!(
            third.map_err(|e| e.kind()),
            Err(io::ErrorKind::WouldBlock),
            "two live engines on one directory"
        );
        drop(new);
    }

    #[test]
    fn qa_unsynced_create_truncate_rolls_back_to_old_bytes() {
        let env = env(1);
        let mut f = env.create_truncate(Path::new("db/f")).unwrap();
        f.write_all(b"durable").unwrap();
        f.sync_all().unwrap();
        env.sync_dir(Path::new("db/f")).unwrap();
        drop(f);
        let mut g = env.create_truncate(Path::new("db/f")).unwrap();
        g.write_all(b"new").unwrap();
        env.crash();
        assert_eq!(env.read_all(Path::new("db/f")).unwrap(), b"durable");
    }

    #[test]
    fn qa_unsynced_remove_and_rename_over_come_back_after_crash() {
        let env = env(1);
        for (name, body) in [("db/a", b"A"), ("db/b", b"B")] {
            let f = env.create_truncate(Path::new(name)).unwrap();
            drop(f);
            env.write_all(Path::new(name), body).unwrap();
        }
        env.rename(Path::new("db/a"), Path::new("db/b")).unwrap();
        assert_eq!(env.read_all(Path::new("db/b")).unwrap(), b"A");
        env.crash();
        assert_eq!(env.read_all(Path::new("db/a")).unwrap(), b"A");
        assert_eq!(env.read_all(Path::new("db/b")).unwrap(), b"B");
        env.remove_file(Path::new("db/a")).unwrap();
        env.crash();
        assert_eq!(env.read_all(Path::new("db/a")).unwrap(), b"A");
        env.remove_file(Path::new("db/a")).unwrap();
        env.sync_dir(Path::new("db/a")).unwrap();
        env.crash();
        assert!(!env.exists(Path::new("db/a")));
    }

    #[test]
    fn qa_paths_in_missing_dirs_and_odd_paths_error_not_panic() {
        let env = env(1);
        let nf = |r: io::Result<()>| r.unwrap_err().kind();
        assert_eq!(
            nf(env.create_truncate(Path::new("nope/x")).map(drop)),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            nf(env.open_append(Path::new("nope/x")).map(drop)),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            nf(env.write_all(Path::new("nope/x"), b"1")),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            nf(env.sync_dir(Path::new("nope/x"))),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            nf(env.rename(Path::new("db/missing"), Path::new("db/y"))),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            nf(env.remove_file(Path::new("db/missing"))),
            io::ErrorKind::NotFound
        );
        assert!(env.read_dir(Path::new("nope")).is_err());
        // no file name at all
        assert!(env.create_truncate(Path::new("/")).is_err());
        assert!(env.create_truncate(Path::new("")).is_err());
        assert!(env.open_read(Path::new("db/..")).is_err());
        // a failed rename into a missing directory must not lose the source
        env.write_all(Path::new("db/src"), b"keep").unwrap();
        assert!(env
            .rename(Path::new("db/src"), Path::new("nope/dst"))
            .is_err());
        assert_eq!(env.read_all(Path::new("db/src")).unwrap(), b"keep");
    }

    #[test]
    fn qa_seek_past_end_then_write_zero_fills_and_negative_seek_errors() {
        let env = env(1);
        let mut f = env.create_truncate(Path::new("db/s")).unwrap();
        f.write_all(b"ab").unwrap();
        f.seek(SeekFrom::Start(5)).unwrap();
        f.write_all(b"z").unwrap();
        assert_eq!(env.read_all(Path::new("db/s")).unwrap(), b"ab\0\0\0z");
        assert!(f.seek(SeekFrom::Current(-100)).is_err());
        assert_eq!(f.seek(SeekFrom::End(0)).unwrap(), 6);
        let mut buf = [0u8; 4];
        // reading at EOF yields 0, not a panic
        let mut r = env.open_read(Path::new("db/s")).unwrap();
        r.seek(SeekFrom::Start(1000)).unwrap();
        assert_eq!(r.read(&mut buf).unwrap(), 0);
        assert!(r.write(b"x").is_err());
        assert!(r.set_len(0).is_err());
    }

    #[test]
    fn a_failed_sync_loses_its_bytes_even_if_a_retry_succeeds() {
        for after in [FailedSync::StaysReadable, FailedSync::Reverts] {
            let env = MemEnv::new(1);
            let path = Path::new("f");
            let mut f = env.open_append(path).unwrap();
            f.write_all(b"one").unwrap();
            f.sync_all().unwrap();
            env.sync_dir(path).unwrap();

            env.fail_sync(1, after);
            f.write_all(b"two").unwrap();
            assert!(f.sync_all().is_err());
            let readable: &[u8] = match after {
                FailedSync::StaysReadable => b"onetwo",
                FailedSync::Reverts => b"one",
            };
            assert_eq!(env.read_all(path).unwrap(), readable);

            f.sync_all().unwrap();
            f.write_all(b"three").unwrap();
            f.sync_all().unwrap();
            env.crash();
            let kept: &[u8] = match after {
                FailedSync::StaysReadable => b"one\0\0\0three",
                FailedSync::Reverts => b"onethree",
            };
            assert_eq!(env.read_all(path).unwrap(), kept);
        }
    }

    #[test]
    fn a_failed_directory_sync_can_be_retried() {
        let env = MemEnv::new(1);
        let path = Path::new("f");
        env.open_append(path).unwrap();
        env.fail_sync(1, FailedSync::StaysReadable);
        assert!(env.sync_dir(path).is_err());
        assert!(!env.clear_fail_sync());
        env.sync_dir(path).unwrap();
        env.crash();
        assert!(env.exists(path));
    }

    #[test]
    fn bytes_cut_and_grown_again_are_stored_as_zeros() {
        let env = MemEnv::new(1);
        let path = Path::new("f");
        env.write_all(path, b"abcdef").unwrap();
        let f = env.open_rw(path).unwrap();
        f.set_len(2).unwrap();
        f.set_len(4).unwrap();
        f.sync_all().unwrap();
        env.crash();
        assert_eq!(env.read_all(path).unwrap(), b"ab\0\0");
    }
}
