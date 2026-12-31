//! A MemEnv that "pulls the plug" after a budget of mutating operations,
//! for crash tests anywhere in the crate. Test-only.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::log::Logger;

use super::mem::{lock, MemEnv};
use super::{Env, EnvFile, EnvLock};

/// Wraps a MemEnv and "pulls the plug" right before the `budget`-th
/// mutating operation: MemEnv::crash() runs and every later call, through
/// the env or any handle it gave out, fails without touching state.
pub(crate) struct Dying {
    pub(crate) mem: Arc<MemEnv>,
    pub(crate) budget: Mutex<u64>,
    pub(crate) dead: AtomicBool,
    pub(crate) ticks: AtomicU64,
    /// How long every fsync takes on the virtual clock: a slow disk.
    pub(crate) sync_nanos: AtomicU64,
    /// Only the process dies: what it wrote but never synced stays readable,
    /// until the next power loss.
    pub(crate) kill_only: AtomicBool,
}

fn dead_err() -> io::Error {
    io::Error::other("qa: process is dead")
}

impl Dying {
    pub(crate) fn new(mem: &Arc<MemEnv>, budget: u64) -> Arc<Dying> {
        Arc::new(Dying {
            mem: mem.clone(),
            budget: Mutex::new(budget),
            dead: AtomicBool::new(false),
            ticks: AtomicU64::new(0),
            sync_nanos: AtomicU64::new(0),
            kill_only: AtomicBool::new(false),
        })
    }
    fn check(&self) -> io::Result<()> {
        if self.dead.load(Ordering::SeqCst) {
            Err(dead_err())
        } else {
            Ok(())
        }
    }
    fn tick(&self) -> io::Result<()> {
        self.check()?;
        let mut b = lock(&self.budget);
        if *b == 0 {
            self.dead.store(true, Ordering::SeqCst);
            if !self.kill_only.load(Ordering::SeqCst) {
                self.mem.crash();
            }
            return Err(dead_err());
        }
        *b -= 1;
        self.ticks.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn sync_delay(&self) {
        let d = self.sync_nanos.load(Ordering::SeqCst);
        self.mem.advance(Duration::from_nanos(d));
    }
    fn wrap(self: &Arc<Self>, f: Box<dyn EnvFile>) -> Box<dyn EnvFile> {
        Box::new(DyingFile {
            inner: f,
            env: self.clone(),
        })
    }
}

struct DyingFile {
    inner: Box<dyn EnvFile>,
    env: Arc<Dying>,
}

impl Read for DyingFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.env.check()?;
        self.inner.read(buf)
    }
}
impl Write for DyingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.env.tick()?;
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.env.check()?;
        self.inner.flush()
    }
}
impl Seek for DyingFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.env.check()?;
        self.inner.seek(pos)
    }
}
impl EnvFile for DyingFile {
    fn sync_all(&self) -> io::Result<()> {
        self.env.tick()?;
        self.env.sync_delay();
        self.inner.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.env.tick()?;
        self.inner.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        self.env.check()?;
        self.inner.len()
    }
}

// newtype so we can implement Env on Arc<Dying> and keep `wrap`
pub(crate) struct DyingEnv(pub(crate) Arc<Dying>);

impl Env for DyingEnv {
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.check()?;
        Ok(self.0.wrap(self.0.mem.open_read(path)?))
    }
    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.check()?;
        Ok(self.0.wrap(self.0.mem.open_rw(path)?))
    }
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.tick()?;
        Ok(self.0.wrap(self.0.mem.open_append(path)?))
    }
    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.tick()?;
        Ok(self.0.wrap(self.0.mem.create_truncate(path)?))
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.0.tick()?;
        self.0.mem.rename(from, to)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.0.tick()?;
        self.0.mem.remove_file(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.0.check()?;
        self.0.mem.read_dir(path)
    }
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.0.tick()?;
        self.0.mem.create_dir_all(path)
    }
    fn exists(&self, path: &Path) -> bool {
        self.0.mem.exists(path)
    }
    fn is_plain_file(&self, path: &Path) -> io::Result<bool> {
        self.0.mem.is_plain_file(path)
    }
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.0.mem.real_path(path)
    }
    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.0.tick()?;
        self.0.sync_delay();
        self.0.mem.sync_dir(path)
    }
    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.0.tick()?;
        self.0.mem.lock_file(path)
    }
    fn now(&self) -> Duration {
        self.0.mem.now()
    }

    fn logger(&self) -> &Logger {
        self.0.mem.logger()
    }
    fn next_u64(&self) -> u64 {
        self.0.mem.next_u64()
    }
    fn spawn(
        &self,
        name: &str,
        body: crate::env::ThreadBody,
    ) -> io::Result<Box<dyn crate::env::EnvThread>> {
        self.0.mem.spawn(name, body)
    }
    fn sleep(&self, d: Duration) {
        self.0.mem.sleep(d)
    }
    fn listen(
        &self,
        addr: std::net::SocketAddr,
    ) -> std::io::Result<Box<dyn crate::env::EnvListener>> {
        self.0.mem.listen(addr)
    }
    fn connect(
        &self,
        addr: std::net::SocketAddr,
        timeout: Duration,
    ) -> std::io::Result<Box<dyn crate::env::EnvStream>> {
        self.0.mem.connect(addr, timeout)
    }

    fn fill_secure_random(&self, buf: &mut [u8]) -> std::io::Result<()> {
        self.0.mem.fill_secure_random(buf)
    }

    fn create_private(
        &self,

        path: &std::path::Path,
    ) -> std::io::Result<Box<dyn crate::env::EnvFile>> {
        self.0.mem.create_private(path)
    }

    fn is_private(&self, path: &std::path::Path) -> std::io::Result<bool> {
        self.0.mem.is_private(path)
    }
}
