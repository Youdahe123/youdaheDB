#![allow(clippy::disallowed_methods, clippy::disallowed_types, dead_code)]
//! Shared by the group commit (#18) and batch write (#70) tests: MemEnv wrapped
//! in `HookEnv`, which counts WAL fsyncs and can hold one open (to pile
//! writers up deterministically) or fail one.

use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use youdaheDB::env::{Env, EnvFile, EnvLock, EnvRef, EnvThread, MemEnv, ThreadBody};
use youdaheDB::log::Logger;
use youdaheDB::Engine;

pub const DIR: &str = "/db";

#[derive(Default)]
pub struct Hooks {
    // WAL fsyncs started, and finished successfully
    pub started: AtomicUsize,
    pub completed: AtomicUsize,
    // while true, every WAL fsync waits inside sync_all
    pub hold: Mutex<bool>,
    pub cv: Condvar,
    // the fsync with this 1-based number (counting `started`) fails
    pub fail_at: AtomicUsize,
    // table files (#16's background flush)
    pub sst: SstHooks,
    // opening a table file to read it: a compaction's merge (#17), or a get
    pub sst_read: ReadHooks,
    // every MANIFEST fsync fails while set, after its write has landed: the
    // record may be on disk though the append reports an error
    pub manifest_sync_fail: AtomicBool,
}

struct ManifestFile {
    inner: Box<dyn EnvFile>,
    hooks: Arc<Hooks>,
}

impl Read for ManifestFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for ManifestFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for ManifestFile {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

impl EnvFile for ManifestFile {
    fn sync_all(&self) -> io::Result<()> {
        if self.hooks.manifest_sync_fail.load(SeqCst) {
            return Err(io::Error::other("injected MANIFEST fsync failure"));
        }
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
}

#[derive(Default)]
pub struct ReadHooks {
    pub started: AtomicUsize,
    // while true, every table open for reading waits
    pub hold: Mutex<bool>,
    pub cv: Condvar,
    // every table open for reading fails while set
    pub fail: AtomicBool,
}

impl ReadHooks {
    pub fn hold(&self, on: bool) {
        *self.hold.lock().unwrap() = on;
        self.cv.notify_all();
    }

    pub fn wait_started(&self, n: usize) {
        let mut held = self.hold.lock().unwrap();
        while self.started.load(SeqCst) < n {
            held = self
                .cv
                .wait_timeout(held, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }
}

#[derive(Default)]
pub struct SstHooks {
    // table fsyncs started
    pub started: AtomicUsize,
    // while true, every table fsync waits inside sync_all
    pub hold: Mutex<bool>,
    pub cv: Condvar,
    // every table fsync fails while set
    pub fail: AtomicBool,
    // the next table fsync panics
    pub panic_once: AtomicBool,
}

impl SstHooks {
    pub fn hold(&self, on: bool) {
        *self.hold.lock().unwrap() = on;
        self.cv.notify_all();
    }

    pub fn wait_started(&self, n: usize) {
        let mut held = self.hold.lock().unwrap();
        while self.started.load(SeqCst) < n {
            held = self
                .cv
                .wait_timeout(held, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }
}

struct SstFile {
    inner: Box<dyn EnvFile>,
    hooks: Arc<Hooks>,
}

impl Read for SstFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for SstFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for SstFile {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

impl EnvFile for SstFile {
    fn sync_all(&self) -> io::Result<()> {
        let h = &self.hooks.sst;
        h.started.fetch_add(1, SeqCst);
        h.cv.notify_all();
        let mut held = h.hold.lock().unwrap();
        while *held {
            held = h.cv.wait(held).unwrap();
        }
        drop(held);
        if h.panic_once.swap(false, SeqCst) {
            panic!("injected panic in a table fsync");
        }
        if h.fail.load(SeqCst) {
            return Err(io::Error::other("injected table fsync failure"));
        }
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
}

fn is_sst(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("sst-"))
}

impl Hooks {
    pub fn hold(&self, on: bool) {
        *self.hold.lock().unwrap() = on;
        self.cv.notify_all();
    }

    // waits until `n` WAL fsyncs have started
    pub fn wait_started(&self, n: usize) {
        let mut held = self.hold.lock().unwrap();
        while self.started.load(SeqCst) < n {
            held = self
                .cv
                .wait_timeout(held, Duration::from_millis(10))
                .unwrap()
                .0;
        }
    }
}

pub struct HookEnv {
    pub inner: EnvRef,
    pub hooks: Arc<Hooks>,
}

struct HookFile {
    pub inner: Box<dyn EnvFile>,
    pub hooks: Arc<Hooks>,
}

impl Read for HookFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for HookFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for HookFile {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

impl EnvFile for HookFile {
    fn sync_all(&self) -> io::Result<()> {
        let n = self.hooks.started.fetch_add(1, SeqCst) + 1;
        self.hooks.cv.notify_all();
        let mut held = self.hooks.hold.lock().unwrap();
        while *held {
            held = self.hooks.cv.wait(held).unwrap();
        }
        drop(held);
        if self.hooks.fail_at.load(SeqCst) == n {
            return Err(io::Error::other("injected fsync failure"));
        }
        self.inner.sync_all()?;
        self.hooks.completed.fetch_add(1, SeqCst);
        Ok(())
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.inner.len()
    }
}

fn is_wal(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("wal-"))
}

impl Env for HookEnv {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        if is_sst(path) {
            let h = &self.hooks.sst_read;
            h.started.fetch_add(1, SeqCst);
            h.cv.notify_all();
            let mut held = h.hold.lock().unwrap();
            while *held {
                held = h.cv.wait(held).unwrap();
            }
            drop(held);
            if h.fail.load(SeqCst) {
                return Err(io::Error::other("injected table read failure"));
            }
        }
        self.inner.open_read(path)
    }
    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.inner.open_rw(path)
    }
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        let file = self.inner.open_append(path)?;
        if path.file_name().is_some_and(|n| n == "MANIFEST") {
            return Ok(Box::new(ManifestFile {
                inner: file,
                hooks: self.hooks.clone(),
            }));
        }
        if !is_wal(path) {
            return Ok(file);
        }
        Ok(Box::new(HookFile {
            inner: file,
            hooks: self.hooks.clone(),
        }))
    }
    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        let file = self.inner.create_truncate(path)?;
        if !is_sst(path) {
            return Ok(file);
        }
        Ok(Box::new(SstFile {
            inner: file,
            hooks: self.hooks.clone(),
        }))
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.inner.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.inner.read_dir(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn exists(&self, path: &Path) -> bool {
        self.inner.exists(path)
    }
    fn is_plain_file(&self, path: &Path) -> io::Result<bool> {
        self.inner.is_plain_file(path)
    }
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.inner.real_path(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.inner.sync_dir(path)
    }
    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.inner.lock_file(path)
    }
    fn now(&self) -> Duration {
        self.inner.now()
    }

    fn logger(&self) -> &Logger {
        self.inner.logger()
    }
    fn next_u64(&self) -> u64 {
        self.inner.next_u64()
    }
    fn spawn(&self, name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
        self.inner.spawn(name, body)
    }
    fn sleep(&self, d: Duration) {
        self.inner.sleep(d)
    }
    fn listen(
        &self,
        addr: std::net::SocketAddr,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvListener>> {
        self.inner.listen(addr)
    }
    fn connect(
        &self,
        addr: std::net::SocketAddr,
        timeout: Duration,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvStream>> {
        self.inner.connect(addr, timeout)
    }
    fn fill_secure_random(&self, buf: &mut [u8]) -> std::io::Result<()> {
        self.inner.fill_secure_random(buf)
    }
    fn create_private(
        &self,
        path: &std::path::Path,
    ) -> std::io::Result<Box<dyn youdaheDB::env::EnvFile>> {
        self.inner.create_private(path)
    }
    fn is_private(&self, path: &std::path::Path) -> std::io::Result<bool> {
        self.inner.is_private(path)
    }
}

pub struct Rig {
    pub mem: Arc<MemEnv>,
    pub hooks: Arc<Hooks>,
    pub env: EnvRef,
}

impl Rig {
    pub fn new(seed: u64) -> Self {
        let mem = Arc::new(MemEnv::new(seed));
        let hooks = Arc::new(Hooks::default());
        let env: EnvRef = Arc::new(HookEnv {
            inner: mem.clone(),
            hooks: hooks.clone(),
        });
        Rig { mem, hooks, env }
    }

    pub fn open(&self) -> Engine {
        Engine::open_with_env(&self.env, DIR).unwrap()
    }

    pub fn syncs(&self) -> usize {
        self.hooks.started.load(SeqCst)
    }
}

pub fn wait_queued(db: &Engine, n: usize) {
    while db.queued_requests() < n {
        thread::yield_now();
    }
}
