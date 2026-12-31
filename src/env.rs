//! Everything the engine needs from the operating system: files, directories,
//! a clock and randomness. Engine code reaches the OS only through [`Env`], so
//! a simulated environment can stand in for the real one and a failing run
//! can be replayed from a seed (#71, groundwork for #29 and #30).
//!
//! [`StdEnv`] is the production implementation: a passthrough to `std` that
//! returns the same `io::Error` kinds the engine saw before this layer
//! existed. This file is the only engine file allowed to touch `std::fs`,
//! `Instant` or `RandomState` directly (enforced by clippy.toml).
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crate::log::Logger;

#[cfg(test)]
pub(crate) mod dying;
pub mod mem;
pub use mem::MemEnv;

/// An open file.
#[allow(clippy::len_without_is_empty)]
pub trait EnvFile: Read + Write + Seek + Send + Sync {
    /// Force the file's data to stable storage.
    fn sync_all(&self) -> io::Result<()>;
    /// Truncate or extend the file.
    fn set_len(&self, len: u64) -> io::Result<()>;
    /// Length of the file behind this handle (not a fresh lookup by path,
    /// which could race with a rename).
    fn len(&self) -> io::Result<u64>;
}

/// A held advisory lock. Dropping it releases the lock.
pub trait EnvLock: Send + Sync {}

/// A thread started with [`Env::spawn`].
pub trait EnvThread: Send {
    /// Waits for the thread to finish. `Err` carries its panic payload.
    fn join(self: Box<Self>) -> std::thread::Result<()>;
}

/// The body of a thread started with [`Env::spawn`].
pub type ThreadBody = Box<dyn FnOnce() + Send + 'static>;

/// A connected byte stream: TCP under [`StdEnv`] (#19).
pub trait EnvStream: Read + Write + Send {
    /// How long a read may block; `None` blocks forever. A read that times
    /// out fails with `WouldBlock` or `TimedOut`, depending on the platform.
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
    /// Shuts both directions. Wakes a read or write blocked on any handle
    /// to this stream.
    fn shutdown(&self) -> io::Result<()>;
    /// Shuts only the reading side: a blocked read returns end-of-stream,
    /// and the stream can still write. A server stopping uses it so a
    /// request in progress can still send its answer.
    fn shutdown_read(&self) -> io::Result<()>;
    /// Whether the reading side has ended: the peer closed or reset the
    /// connection, or `shutdown_read` was called here. Doesn't block and
    /// reads nothing; bytes still waiting count as open, even with a close
    /// behind them. Switches every handle to this stream to nonblocking for
    /// a moment, so no other thread may be reading or writing. After an
    /// `Err` the stream may be stuck that way: close it.
    fn peer_closed(&self) -> io::Result<bool>;
    /// Another handle to the same stream.
    fn try_clone(&self) -> io::Result<Box<dyn EnvStream>>;
    fn peer_addr(&self) -> io::Result<SocketAddr>;
}

/// A socket accepting connections (#19).
pub trait EnvListener: Send + Sync {
    /// Waits for the next connection.
    fn accept(&self) -> io::Result<(Box<dyn EnvStream>, SocketAddr)>;
    /// The bound address, with the real port when port 0 was asked for.
    fn local_addr(&self) -> io::Result<SocketAddr>;
}

pub(crate) fn no_network() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "this environment has no network (the simulator's comes with #29)",
    )
}

pub trait Env: Send + Sync + 'static {
    /// Open an existing file read-only. NotFound if it is missing.
    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>>;
    /// Open an existing file read+write. Never creates: NotFound if missing.
    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>>;
    /// Open for appending, creating the file if missing. Every write lands at
    /// the end of the file, including after a `set_len` rollback.
    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>>;
    /// Create the file, truncating it if it already exists (`File::create`).
    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>>;
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    /// Full paths of the directory's entries, in no particular order.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>>;
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
    fn exists(&self, path: &Path) -> bool;
    /// Whether `path` is a plain file, after following links. Asked before
    /// opening a file that came from someone else: a device can be read
    /// forever, and opening a pipe waits for a writer. Only the real file
    /// system has anything else, so other environments keep the default.
    fn is_plain_file(&self, _path: &Path) -> io::Result<bool> {
        Ok(true)
    }
    /// The one real path of something that exists: absolute, with links and
    /// `..` resolved. The default suits an environment without links.
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        Ok(path.to_path_buf())
    }
    /// Make the directory entry for `path` durable by syncing its parent
    /// directory (an empty parent means "."). A no-op where unsupported.
    fn sync_dir(&self, path: &Path) -> io::Result<()>;
    /// Take an exclusive lock on `path`, creating it if missing and never
    /// truncating it. `WouldBlock` if someone else holds it.
    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>>;
    /// Monotonic time since an arbitrary fixed origin.
    fn now(&self) -> Duration;
    /// Where engine code logs (#47). Wrappers must forward, so a test that
    /// reads the log sees every line.
    fn logger(&self) -> &Logger;
    fn next_u64(&self) -> u64;
    /// Starts a named background thread (#16). Wrappers must forward to the
    /// environment they wrap, so a simulated one controls every thread.
    fn spawn(&self, name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>>;
    /// Pauses the calling thread (#17's rate limiter). A simulated
    /// environment advances its clock instead of waiting.
    fn sleep(&self, d: Duration);
    /// Binds a listening socket (#19). Required, so a wrapping environment
    /// can't silently lose the network; one without a network, such as
    /// [`mem::MemEnv`] for now, returns `Unsupported`.
    fn listen(&self, addr: SocketAddr) -> io::Result<Box<dyn EnvListener>>;
    /// Connects to `addr`, giving up after `timeout`.
    fn connect(&self, addr: SocketAddr, timeout: Duration) -> io::Result<Box<dyn EnvStream>>;

    /// Fills `buf` with cryptographically secure random bytes (#117), for
    /// nonces, salts and secrets. Never falls back to [`Env::next_u64`]:
    /// where the OS has no secure source this is an error.
    fn fill_secure_random(&self, buf: &mut [u8]) -> io::Result<()>;
    /// Creates a new file only its owner can read or write (mode 0600 on
    /// unix, an access list naming only the current user on Windows).
    /// `AlreadyExists` if the path is taken: never opens an existing
    /// file, so a racing writer or a planted link can't be reused.
    fn create_private(&self, path: &Path) -> io::Result<Box<dyn EnvFile>>;
    /// Whether nobody but the owner may read or write `path` (no group or
    /// other permission bits on unix; on Windows administrators and the
    /// system may too, as root may on unix).
    fn is_private(&self, path: &Path) -> io::Result<bool>;
}

struct StdThread(std::thread::JoinHandle<()>);

impl EnvThread for StdThread {
    fn join(self: Box<Self>) -> std::thread::Result<()> {
        self.0.join()
    }
}

/// An OS thread: what [`StdEnv::spawn`] does, for environments that run real
/// threads (MemEnv, for now).
pub fn spawn_os_thread(name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
    let handle = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(body)?;
    Ok(Box::new(StdThread(handle)))
}

pub type EnvRef = Arc<dyn Env>;

/// Where [`write_tmp`] puts the new contents of `path`.
pub(crate) fn tmp_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

/// First half of replacing a file whole: writes and syncs `bytes` next to
/// `path`. `path` itself isn't touched, so after an error the caller can
/// carry on with it, and try again later.
pub(crate) fn write_tmp(env: &EnvRef, path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = tmp_path(path);
    let written = env.create_truncate(&tmp).and_then(|mut f| {
        f.write_all(bytes)?;
        f.sync_all()
    });
    if written.is_err() {
        let _ = env.remove_file(&tmp);
    }
    written
}

/// Second half: puts the file [`write_tmp`] wrote at `path`. A crash leaves
/// the old file or the whole new one. After an error it could be either, so
/// the caller must not build on `path` until it is reopened.
pub(crate) fn install_tmp(env: &EnvRef, path: &Path) -> io::Result<()> {
    env.rename(&tmp_path(path), path)?;
    env.sync_dir(path)
}

/// The shared production environment.
pub fn std_env() -> EnvRef {
    static ENV: OnceLock<EnvRef> = OnceLock::new();
    ENV.get_or_init(|| Arc::new(StdEnv::new())).clone()
}

/// Passthrough to the real operating system.
pub struct StdEnv {
    origin: Instant,
    logger: Logger,
}

impl StdEnv {
    pub fn new() -> Self {
        StdEnv {
            origin: Instant::now(),
            logger: Logger::stderr(),
        }
    }
}

impl Default for StdEnv {
    fn default() -> Self {
        Self::new()
    }
}

struct StdFile(File);

impl Read for StdFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for StdFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Seek for StdFile {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

impl EnvFile for StdFile {
    fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.0.set_len(len)
    }
    fn len(&self) -> io::Result<u64> {
        Ok(self.0.metadata()?.len())
    }
}

struct StdLock(#[allow(dead_code)] File);

impl EnvLock for StdLock {}

fn boxed(file: File) -> Box<dyn EnvFile> {
    Box::new(StdFile(file))
}

struct StdStream(TcpStream);

impl Read for StdStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Write for StdStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Windows buffers one write whole, however large, so a peer that
        // never reads would hold megabytes the server's memory budget and
        // write deadline can't see. In pieces, a full buffer blocks.
        let n = if cfg!(windows) {
            buf.len().min(64 << 10)
        } else {
            buf.len()
        };
        self.0.write(&buf[..n])
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl EnvStream for StdStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_read_timeout(timeout)
    }
    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.0.set_write_timeout(timeout)
    }
    fn shutdown(&self) -> io::Result<()> {
        let r = match self.0.shutdown(Shutdown::Both) {
            // macOS refuses Both once the reading side is shut (after
            // shutdown_read), but still shuts the writing side alone, which
            // is what wakes a blocked write; or the peer has already gone
            Err(e) if e.kind() == io::ErrorKind::NotConnected => {
                match self.0.shutdown(Shutdown::Write) {
                    Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(()),
                    r => r,
                }
            }
            r => r,
        };
        #[cfg(windows)]
        youdahedb_sys::wake_blocked(&self.0);
        r
    }
    fn shutdown_read(&self) -> io::Result<()> {
        let r = match self.0.shutdown(Shutdown::Read) {
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(()),
            r => r,
        };
        // Windows leaves a read that is already waiting asleep. This also
        // cuts off an answer stuck behind a client that isn't reading.
        #[cfg(windows)]
        youdahedb_sys::wake_blocked(&self.0);
        r
    }
    fn peer_closed(&self) -> io::Result<bool> {
        self.0.set_nonblocking(true)?;
        let peeked = self.0.peek(&mut [0]);
        self.0.set_nonblocking(false)?;
        Ok(match peeked {
            Ok(n) => n == 0,
            Err(e) => !matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ),
        })
    }
    fn try_clone(&self) -> io::Result<Box<dyn EnvStream>> {
        Ok(Box::new(StdStream(self.0.try_clone()?)))
    }
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.0.peer_addr()
    }
}

struct StdListener(TcpListener);

impl EnvListener for StdListener {
    fn accept(&self) -> io::Result<(Box<dyn EnvStream>, SocketAddr)> {
        let (stream, peer) = self.0.accept()?;
        // replies are small and come one per request: don't hold them for
        // Nagle's algorithm
        stream.set_nodelay(true)?;
        Ok((Box::new(StdStream(stream)), peer))
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

impl Env for StdEnv {
    fn listen(&self, addr: SocketAddr) -> io::Result<Box<dyn EnvListener>> {
        Ok(Box::new(StdListener(TcpListener::bind(addr)?)))
    }

    fn connect(&self, addr: SocketAddr, timeout: Duration) -> io::Result<Box<dyn EnvStream>> {
        let stream = TcpStream::connect_timeout(&addr, timeout)?;
        stream.set_nodelay(true)?;
        Ok(Box::new(StdStream(stream)))
    }

    fn fill_secure_random(&self, buf: &mut [u8]) -> io::Result<()> {
        #[cfg(windows)]
        {
            if youdahedb_sys::fill_secure_random(buf) {
                Ok(())
            } else {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "no secure random source (ProcessPrng failed)",
                ))
            }
        }
        #[cfg(not(windows))]
        File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(buf))
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("no secure random source (/dev/urandom): {e}"),
                )
            })
    }

    fn create_private(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        #[cfg(windows)]
        return youdahedb_sys::create_private(path).map(boxed);
        #[cfg(not(windows))]
        {
            let mut opts = OpenOptions::new();
            opts.write(true).read(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            opts.open(path).map(boxed)
        }
    }

    fn is_private(&self, path: &Path) -> io::Result<bool> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            Ok(fs::metadata(path)?.permissions().mode() & 0o077 == 0)
        }
        #[cfg(windows)]
        return youdahedb_sys::is_private(&File::open(path)?);
        #[cfg(not(any(unix, windows)))]
        fs::metadata(path).map(|_| true)
    }

    fn open_read(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        File::open(path).map(boxed)
    }

    fn open_rw(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .map(boxed)
    }

    fn open_append(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map(boxed)
    }

    fn create_truncate(&self, path: &Path) -> io::Result<Box<dyn EnvFile>> {
        File::create(path).map(boxed)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        fs::read_dir(path)?
            .map(|entry| entry.map(|e| e.path()))
            .collect()
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn is_plain_file(&self, path: &Path) -> io::Result<bool> {
        Ok(std::fs::metadata(path)?.is_file())
    }

    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        std::fs::canonicalize(path)
    }

    fn sync_dir(&self, path: &Path) -> io::Result<()> {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        #[cfg(not(windows))]
        let dir = File::open(parent)?;
        // Windows opens a directory only with this flag, and flushes it only
        // through a handle that may write
        #[cfg(windows)]
        let dir = {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            OpenOptions::new()
                .write(true)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(parent)?
        };
        dir.sync_all()
    }

    fn lock_file(&self, path: &Path) -> io::Result<Box<dyn EnvLock>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock().map_err(|error| match error {
            fs::TryLockError::WouldBlock => io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{} is locked by another process", path.display()),
            ),
            fs::TryLockError::Error(error) => error,
        })?;
        Ok(Box::new(StdLock(file)))
    }

    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn logger(&self) -> &Logger {
        &self.logger
    }

    fn spawn(&self, name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
        spawn_os_thread(name, body)
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }

    fn next_u64(&self) -> u64 {
        use std::hash::{BuildHasher, Hasher};
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (StdStream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        (StdStream(l.accept().unwrap().0), client)
    }

    // a close takes a moment to cross the loopback
    fn closes(s: &StdStream) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if s.peer_closed().unwrap() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }

    #[test]
    fn peer_closed_sees_a_close_a_reset_and_our_own_shutdown_read() {
        let (s, client) = pair();
        assert!(!s.peer_closed().unwrap());
        drop(client);
        assert!(closes(&s));

        // closing with bytes unread resets the connection
        let (mut s, client) = pair();
        s.write_all(b"unread").unwrap();
        client.peek(&mut [0]).unwrap();
        drop(client);
        assert!(closes(&s));

        let (s, _client) = pair();
        s.shutdown_read().unwrap();
        assert!(closes(&s));
    }

    #[test]
    fn peer_closed_leaves_waiting_bytes_and_blocking_reads_alone() {
        let (mut s, mut client) = pair();
        let wait = Duration::from_millis(100);
        s.set_read_timeout(Some(wait)).unwrap();
        assert!(!s.peer_closed().unwrap());
        let start = Instant::now();
        assert!(s.read(&mut [0]).is_err());
        assert!(start.elapsed() >= wait / 2, "the read didn't block");

        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.write_all(b"next").unwrap();
        let mut got = [0; 4];
        s.0.peek(&mut got).unwrap();
        assert!(!s.peer_closed().unwrap());
        s.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"next");
    }
}
