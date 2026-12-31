//! A TCP server for the engine (#19), speaking the protocol in [`crate::wire`].
//!
//! One thread per connection, started through [`Env::spawn`](crate::env::Env::spawn). Requests on a
//! connection are answered one at a time, in order. Every read and write
//! has an absolute deadline, so a client that trickles bytes can't hold a
//! connection open. A shared byte budget bounds the memory all connections
//! hold for request bodies and SCAN pages. A SCAN collects its page while
//! holding the engine's read lock and releases it before writing, so writers
//! never wait on a slow client's socket.
//!
//! With a users file the server authenticates every connection with
//! SCRAM-SHA-256 (#117); without one it offers only the `NONE` mechanism.
//! There is no encryption either way, so by default the server refuses to
//! listen on anything but a loopback address.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::crypto::base64_encode;
use crate::docs::sql::SqlError;
use crate::engine::Engine;
use crate::env::{EnvListener, EnvRef, EnvStream, EnvThread};
use crate::log::{log_error, panic_message};
use crate::scram::{ServerSession, MECHANISM};
use crate::users::UsersFile;
use crate::wire::{
    self, kind, ErrorCode, Request, Response, WireError, HEADER_LEN, MAX_FRAME, MAX_HELLO_FRAME,
    MAX_RESPONSE_FRAME, MAX_SCAN_BYTES, MAX_SCAN_ROWS, MIN_VERSION, ROW_OVERHEAD, VERSION,
};

/// How long shutdown lets requests in progress send their answers before
/// it closes every connection outright.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

/// How long a refused connection's last bytes are read before it closes,
/// on Windows.
const REFUSED_DRAIN: Duration = Duration::from_millis(100);

/// How long a failed login waits before it is answered (#117).
pub const AUTH_FAILURE_DELAY: Duration = Duration::from_secs(1);

/// The most edge rows (and filter reads) one GRAPH_TRAVERSE may visit; a
/// request asking for more, or for 0, gets this.
pub const TRAVERSE_MAX_VISITS: u32 = 100_000;
/// The most paths one GRAPH_TRAVERSE may return.
pub const TRAVERSE_MAX_RESULTS: u32 = 1_000;
/// The longest one GRAPH_TRAVERSE may run, in milliseconds: well under a
/// client's 10 s read timeout, so a retried traversal can't run twice for
/// long.
pub const TRAVERSE_TIMEOUT_MS: u32 = 3_000;
/// The most bytes of ids and labels one GRAPH_TRAVERSE may return. The
/// wire adds a few bytes per node and step, so a walk at every cap can
/// still pass one response frame by a little: those last paths are cut
/// and the answer says "size".
pub const TRAVERSE_MAX_RESULT_BYTES: u32 = 4 << 20;

/// Server settings. [`ServerConfig::default`] listens on 127.0.0.1:7878.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    /// Listen on a non-loopback address even though there is no encryption:
    /// anyone on the path can read the traffic and take over a session after
    /// login, and without `users` anyone who can reach the port can read and
    /// write everything.
    pub allow_plaintext_remote: bool,
    /// Who may log in (#117). With users, every connection must
    /// authenticate with SCRAM-SHA-256 and `NONE` is refused; without, only
    /// `NONE` is offered.
    pub users: Option<Arc<UsersFile>>,
    /// With users: connections still logging in, at most. One more is told
    /// Busy and closed.
    pub max_unauthenticated: usize,
    /// With users: connections still logging in from one IPv4 address or
    /// one IPv6 /64, at most.
    pub max_unauthenticated_per_ip: usize,
    /// Connections served at once; one more is told Busy and closed.
    pub max_connections: usize,
    /// Bytes all connections may hold at once for request bodies and SCAN
    /// pages. A request that would go over is answered Busy.
    pub memory_budget: usize,
    /// Time from connecting to a complete Hello.
    pub handshake_timeout: Duration,
    /// Time a connection may sit between requests.
    pub idle_timeout: Duration,
    /// Time to receive the rest of a frame once its first byte arrived.
    pub frame_timeout: Duration,
    /// Time to write a whole response.
    pub write_timeout: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 7878)),
            allow_plaintext_remote: false,
            users: None,
            max_unauthenticated: 64,
            max_unauthenticated_per_ip: 8,
            max_connections: 256,
            memory_budget: 512 << 20,
            handshake_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(300),
            frame_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(10),
        }
    }
}

/// Whether `addr` only accepts connections from this machine. The one check
/// both [`Server::start`] and config validation use, so they can't disagree.
/// `::ffff:127.0.0.1` counts (it is 127.0.0.1); `::ffff:10.0.0.1` doesn't.
pub fn is_loopback_addr(addr: &SocketAddr) -> bool {
    addr.ip().to_canonical().is_loopback()
}

/// A running server. Dropping it (or calling [`Server::shutdown`]) stops
/// accepting, closes every connection after its current request, and
/// joins every thread.
pub struct Server {
    shared: Arc<Shared>,
    addr: SocketAddr,
    accept: Mutex<Option<Box<dyn EnvThread>>>,
}

struct Shared {
    engine: Engine,
    env: EnvRef,
    cfg: ServerConfig,
    stop: AtomicBool,
    accept_exited: AtomicBool,
    conns: Mutex<Conns>,
    budget: Mutex<usize>,
    // taken after `conns` when both are held; a slot's drop takes only this
    unauth: Mutex<Unauth>,
}

/// Connections still logging in, in all and per address group.
#[derive(Default)]
struct Unauth {
    total: usize,
    by_ip: BTreeMap<IpAddr, usize>,
}

/// One connection's place among those still logging in. Given back when
/// it drops: after Welcome, or however the connection ends (an early
/// return, a timeout, a panic).
struct UnauthSlot {
    shared: Arc<Shared>,
    group: IpAddr,
}

impl Drop for UnauthSlot {
    fn drop(&mut self) {
        let mut u = lock(&self.shared.unauth);
        u.total -= 1;
        if let Some(n) = u.by_ip.get_mut(&self.group) {
            *n -= 1;
            if *n == 0 {
                u.by_ip.remove(&self.group);
            }
        }
    }
}

// IPv4 addresses one by one; IPv6 by /64, the block one host usually gets
fn ip_group(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let s = v6.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        v4 => v4,
    }
}

#[derive(Default)]
struct Conns {
    next_id: u64,
    // a second handle to each open connection, to shut it from outside
    open: BTreeMap<u64, Box<dyn EnvStream>>,
    threads: Vec<(u64, Box<dyn EnvThread>)>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // nothing here is left half-updated by a panic: keep serving
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Server {
    /// Binds `cfg.listen` and starts accepting connections on a background
    /// thread. Port 0 picks a free port; [`Server::local_addr`] says which.
    pub fn start(engine: Engine, env: &EnvRef, cfg: ServerConfig) -> io::Result<Server> {
        if !cfg.allow_plaintext_remote && !is_loopback_addr(&cfg.listen) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing to listen on {}: the server has no encryption, so it only \
                     listens on loopback addresses unless allow_plaintext_remote is set",
                    cfg.listen
                ),
            ));
        }
        if cfg.users.is_some() {
            // nonces need it; find out now, not at the first login
            env.fill_secure_random(&mut [0u8; 8])?;
        }
        let listener = env.listen(cfg.listen)?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            engine,
            env: env.clone(),
            budget: Mutex::new(cfg.memory_budget),
            cfg,
            stop: AtomicBool::new(false),
            accept_exited: AtomicBool::new(false),
            conns: Mutex::new(Conns::default()),
            unauth: Mutex::new(Unauth::default()),
        });
        let s = shared.clone();
        let accept = env.spawn("ydb-accept", Box::new(move || accept_loop(&s, listener)))?;
        Ok(Server {
            shared,
            addr,
            accept: Mutex::new(Some(accept)),
        })
    }

    /// The address the server is listening on.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Connections open right now.
    pub fn connections(&self) -> usize {
        lock(&self.shared.conns).open.len()
    }

    /// Connections still logging in right now (always 0 without users).
    pub fn unauthenticated(&self) -> usize {
        lock(&self.shared.unauth).total
    }

    /// Stops the server: no new connections, every open one closed once its
    /// current request is answered, every thread joined. Safe to call twice.
    pub fn shutdown(&self) {
        let Some(accept) = lock(&self.accept).take() else {
            return;
        };
        let shared = &self.shared;
        let env = &shared.env;
        shared.stop.store(true, Ordering::SeqCst);
        // stop reading: an idle connection sees end-of-stream and is told
        // SHUTTING_DOWN; one in the middle of a request still sends its answer
        for stream in lock(&shared.conns).open.values() {
            let _ = stream.shutdown_read();
        }
        // accept() can't be interrupted: connect to wake it, and again until
        // it has exited, since one connect can fail (a full backlog)
        let wake = match self.addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => {
                SocketAddr::from((Ipv4Addr::LOCALHOST, self.addr.port()))
            }
            IpAddr::V6(ip) if ip.is_unspecified() => {
                SocketAddr::from((Ipv6Addr::LOCALHOST, self.addr.port()))
            }
            _ => self.addr,
        };
        while !shared.accept_exited.load(Ordering::SeqCst) {
            let _ = env.connect(wake, Duration::from_millis(200));
            env.sleep(Duration::from_millis(10));
        }
        let _ = accept.join();
        // the accept thread is gone, so no connection is added after this.
        // Answers in progress get a grace period; then whatever is left (a
        // client that never reads its answer, say) is cut off
        let grace = env.now() + SHUTDOWN_GRACE;
        while !lock(&shared.conns).open.is_empty() && env.now() < grace {
            env.sleep(Duration::from_millis(10));
        }
        for stream in lock(&shared.conns).open.values() {
            let _ = stream.shutdown();
        }
        let threads = std::mem::take(&mut lock(&shared.conns).threads);
        for (_, t) in threads {
            let _ = t.join();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn accept_loop(shared: &Arc<Shared>, listener: Box<dyn EnvListener>) {
    loop {
        let accepted = listener.accept();
        if shared.stop.load(Ordering::SeqCst) {
            shared.accept_exited.store(true, Ordering::SeqCst);
            return;
        }
        match accepted {
            Ok((stream, peer)) => admit(shared, stream, peer),
            // out of file descriptors and the like: back off, don't spin
            Err(_) => shared.env.sleep(Duration::from_millis(50)),
        }
    }
}

fn admit(shared: &Arc<Shared>, stream: Box<dyn EnvStream>, peer: SocketAddr) {
    let finished = {
        let mut conns = lock(&shared.conns);
        // threads whose connection is gone have exited or are about to
        let (done, running): (Vec<_>, Vec<_>) = std::mem::take(&mut conns.threads)
            .into_iter()
            .partition(|(id, _)| !conns.open.contains_key(id));
        conns.threads = running;
        if conns.open.len() >= shared.cfg.max_connections || shared.stop.load(Ordering::SeqCst) {
            drop(conns);
            refuse(stream, ErrorCode::BUSY, "too many connections");
            return join_all(done);
        }
        let slot = if shared.cfg.users.is_some() {
            let group = ip_group(peer.ip());
            let mut u = lock(&shared.unauth);
            let here = u.by_ip.get(&group).copied().unwrap_or(0);
            if u.total >= shared.cfg.max_unauthenticated
                || here >= shared.cfg.max_unauthenticated_per_ip
            {
                drop(u);
                drop(conns);
                refuse(
                    stream,
                    ErrorCode::BUSY,
                    "too many connections logging in; retry with backoff",
                );
                return join_all(done);
            }
            u.total += 1;
            *u.by_ip.entry(group).or_insert(0) += 1;
            Some(UnauthSlot {
                shared: shared.clone(),
                group,
            })
        } else {
            None
        };
        let Ok(handle) = stream.try_clone() else {
            drop(conns);
            drop(slot);
            return join_all(done);
        };
        let id = conns.next_id;
        conns.next_id += 1;
        conns.open.insert(id, handle);
        let s = shared.clone();
        let body = Box::new(move || serve(&s, id, stream, slot));
        match shared.env.spawn("ydb-conn", body) {
            Ok(t) => conns.threads.push((id, t)),
            Err(_) => {
                conns.open.remove(&id);
            }
        }
        done
    };
    join_all(finished);
}

fn join_all(threads: Vec<(u64, Box<dyn EnvThread>)>) {
    for (_, t) in threads {
        let _ = t.join();
    }
}

// a short write timeout: a peer that won't read can't stall the accept loop
fn refuse(mut stream: Box<dyn EnvStream>, code: ErrorCode, message: &str) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
    let frame = Response::Error {
        code,
        message: message.into(),
    }
    .encode(0);
    let _ = stream.write_all(&frame);
    let _ = stream.shutdown();
}

fn serve(shared: &Arc<Shared>, id: u64, stream: Box<dyn EnvStream>, slot: Option<UnauthSlot>) {
    let mut conn = Conn {
        stream,
        env: shared.env.clone(),
        unauth: slot,
    };
    // A panic is a bug, but it closes only this connection. One inside an
    // engine call that held the engine's lock poisons it, and every later
    // request then gets an engine error.
    let outcome = catch_unwind(AssertUnwindSafe(|| conn.run(shared)));
    if let Err(panic) = outcome {
        let msg = panic_message(&*panic);
        log_error!(
            shared.env,
            "youdaheDB server: a connection panicked and was closed: {msg}"
        );
    }
    let _ = conn.stream.shutdown();
    // a panic mid-login gives its slot back here
    conn.unauth = None;
    lock(&shared.conns).open.remove(&id);
}

/// Bytes reserved from the shared budget, returned on drop.
struct Reserved<'a> {
    budget: &'a Mutex<usize>,
    n: usize,
}

impl Shared {
    fn reserve(&self, n: usize) -> Option<Reserved<'_>> {
        let mut left = lock(&self.budget);
        *left = left.checked_sub(n)?;
        Some(Reserved {
            budget: &self.budget,
            n,
        })
    }
}

impl Reserved<'_> {
    // keeps `n` bytes (if fewer than held) and returns the rest
    fn shrink_to(&mut self, n: usize) {
        if n < self.n {
            *lock(self.budget) += self.n - n;
            self.n = n;
        }
    }
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        *lock(self.budget) += self.n;
    }
}

struct Conn {
    stream: Box<dyn EnvStream>,
    env: EnvRef,
    // held until Welcome
    unauth: Option<UnauthSlot>,
}

// A connection ends: the client left, a deadline passed, the server is
// stopping, or the protocol was broken badly enough to close. The reason
// changes nothing, so it isn't kept.
struct Closed;

impl From<io::Error> for Closed {
    fn from(_: io::Error) -> Self {
        Closed
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "deadline passed")
}

impl Conn {
    fn run(&mut self, shared: &Shared) {
        let _ = self.session(shared);
    }

    fn session(&mut self, shared: &Shared) -> Result<(), Closed> {
        let cfg = &shared.cfg;
        // handshake: the whole Hello by one deadline
        let deadline = self.env.now() + cfg.handshake_timeout;
        let mut first = [0u8; 1];
        self.read_by(&mut first, deadline)?;
        let (frame, _reserved) =
            match self.read_frame(first[0], MAX_HELLO_FRAME, deadline, shared)? {
                Ok(f) => f,
                Err(e) => return self.fatal(0, e),
            };
        if frame.kind != kind::HELLO {
            return self.fatal(
                frame.id,
                WireError::new(ErrorCode::HANDSHAKE_REQUIRED, "send Hello first"),
            );
        }
        if frame.flags != 0 {
            return self.fatal(
                frame.id,
                WireError::new(
                    ErrorCode::BAD_REQUEST,
                    format!("flags {:#04x}: none are defined", frame.flags),
                ),
            );
        }
        let version: u16;
        // the logged-in user is read-only: every write is refused (#129)
        let mut readonly = false;
        match Request::decode(frame.kind, &frame.body) {
            Ok(Request::Hello {
                min_version,
                max_version,
                mechanism,
                ..
            }) => {
                // the newest version both sides speak
                let picked = max_version.min(VERSION);
                if picked < min_version || picked < MIN_VERSION {
                    return self.fatal(
                        frame.id,
                        WireError::new(
                            ErrorCode::UNSUPPORTED_VERSION,
                            format!(
                                "server speaks versions {MIN_VERSION} to {VERSION}; client \
                                 asked for {min_version} to {max_version}"
                            ),
                        ),
                    );
                }
                version = picked;
                match &cfg.users {
                    None if mechanism != "NONE" => {
                        return self.fatal(
                            frame.id,
                            WireError::new(
                                ErrorCode::AUTH_FAILED,
                                format!("mechanism {mechanism:?} is not offered; only NONE"),
                            ),
                        );
                    }
                    None => {}
                    Some(_) if mechanism != MECHANISM => {
                        return self.fatal(
                            frame.id,
                            WireError::new(
                                ErrorCode::AUTH_FAILED,
                                format!(
                                    "mechanism {mechanism:?} is not offered; this server \
                                     requires {MECHANISM}"
                                ),
                            ),
                        );
                    }
                    Some(users) => readonly = self.scram(shared, users, deadline)?,
                }
            }
            Ok(_) => unreachable!("a HELLO frame decodes to Hello"),
            Err(e) => return self.fatal(frame.id, e),
        }
        let welcome = Response::Welcome {
            version,
            capabilities: 0,
        };
        self.send(frame.id, &welcome, cfg.write_timeout)?;
        self.unauth = None;

        loop {
            if shared.stop.load(Ordering::SeqCst) {
                return self.fatal(
                    0,
                    WireError::new(ErrorCode::SHUTTING_DOWN, "server stopping"),
                );
            }
            let idle = self.env.now() + cfg.idle_timeout;
            if self.read_by(&mut first, idle).is_err() {
                // shutdown closed the reading side; the writing side is open
                if shared.stop.load(Ordering::SeqCst) {
                    return self.fatal(
                        0,
                        WireError::new(ErrorCode::SHUTTING_DOWN, "server stopping"),
                    );
                }
                return Err(Closed); // left, or went idle too long
            }
            let deadline = self.env.now() + cfg.frame_timeout;
            // the body's reservation is held until its answer is sent
            let (frame, _request_bytes) =
                match self.read_frame(first[0], MAX_FRAME, deadline, shared)? {
                    Ok(f) => f,
                    // a bad length, or a body that didn't fit the budget and was
                    // never read: either way the stream is out of step
                    Err(e) => return self.fatal(0, e),
                };
            let left = Cell::new(false);
            let cancelled = || {
                left.set(client_left(&*self.stream, &shared.stop));
                left.get()
            };
            let (response, _response_bytes) = if frame.flags != 0 {
                let e = WireError::new(
                    ErrorCode::BAD_REQUEST,
                    format!("flags {:#04x}: none are defined", frame.flags),
                );
                (error(e), None)
            } else {
                match Request::decode(frame.kind, &frame.body) {
                    Ok(req) if req.since() > version => {
                        let e = WireError::new(
                            ErrorCode::BAD_REQUEST,
                            format!(
                                "this request needs protocol version {}; the connection \
                                 speaks {version}",
                                req.since()
                            ),
                        );
                        (error(e), None)
                    }
                    Ok(req) if readonly && req.is_write() => {
                        let e = WireError::new(
                            ErrorCode::READ_ONLY,
                            "this user is read-only; the request was not run",
                        );
                        (error(e), None)
                    }
                    Ok(req) => {
                        drop(frame.body);
                        execute(shared, req, readonly, &cancelled)
                    }
                    Err(e) => (error(e), None),
                }
            };
            if left.get() {
                return Err(Closed); // the query was dropped with its client
            }
            self.send(frame.id, &response, cfg.write_timeout)?;
        }
    }

    // Reads the rest of a frame whose first byte is `first`. A frame whose
    // length is bad or whose body doesn't fit the budget comes back as a
    // WireError: the caller answers it and closes.
    fn read_frame<'s>(
        &mut self,
        first: u8,
        max: u32,
        deadline: Duration,
        shared: &'s Shared,
    ) -> Result<Result<(wire::Frame, Reserved<'s>), WireError>, Closed> {
        let mut len = [first, 0, 0, 0];
        self.read_by(&mut len[1..], deadline)?;
        let len = u32::from_le_bytes(len);
        if let Err(e) = wire::check_len(len, max) {
            return Ok(Err(e));
        }
        let mut header = [0u8; HEADER_LEN];
        self.read_by(&mut header, deadline)?;
        let body_len = len as usize - HEADER_LEN;
        // reserved before the body is allocated, so a flood of large
        // frames is refused, not buffered: twice the body, for the bytes
        // and the strings decoded from them
        let Some(reserved) = shared.reserve(2 * body_len) else {
            return Ok(Err(WireError::new(
                ErrorCode::BUSY,
                "server out of memory budget",
            )));
        };
        let mut body = vec![0u8; body_len];
        self.read_by(&mut body, deadline)?;
        let frame = wire::Frame {
            kind: header[0],
            flags: header[1],
            id: u32::from_le_bytes(header[2..6].try_into().unwrap()),
            body,
        };
        Ok(Ok((frame, reserved)))
    }

    // Fills `buf` by `deadline`, however slowly the bytes arrive: the
    // timeout is reset to the time left before every read.
    fn read_by(&mut self, buf: &mut [u8], deadline: Duration) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let now = self.env.now();
            if now >= deadline {
                return Err(timed_out());
            }
            self.stream.set_read_timeout(Some(deadline - now))?;
            match self.stream.read(&mut buf[done..]) {
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => done += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn send(&mut self, id: u32, response: &Response, within: Duration) -> io::Result<()> {
        let frame = response.encode(id);
        let deadline = self.env.now() + within;
        let mut done = 0;
        while done < frame.len() {
            let now = self.env.now();
            if now >= deadline {
                return Err(timed_out());
            }
            self.stream.set_write_timeout(Some(deadline - now))?;
            match self.stream.write(&frame[done..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => done += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted
                            | io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    // answers with the error, then closes
    fn fatal<T>(&mut self, id: u32, e: WireError) -> Result<T, Closed> {
        let sent = self.send(id, &error(e), Duration::from_secs(1));
        // Closing with bytes unread resets the connection, and Windows then
        // throws away an answer the client hasn't read yet. So take what it
        // already sent, until it leaves or a short deadline passes.
        if cfg!(windows) && sent.is_ok() {
            let deadline = self.env.now() + REFUSED_DRAIN;
            let mut buf = [0u8; 4096];
            while self.read_by(&mut buf, deadline).is_ok() {}
        }
        Err(Closed)
    }

    /// The SCRAM-SHA-256 exchange between Hello and Welcome, all within the
    /// handshake deadline. Every failure gets the same answer, a second
    /// late, and closes. On success, whether the user is read-only.
    fn scram(
        &mut self,
        shared: &Shared,
        users: &UsersFile,
        deadline: Duration,
    ) -> Result<bool, Closed> {
        let (id, client_first) = self.auth_frame(shared, deadline)?;
        let mut raw = [0u8; 24];
        if self.env.fill_secure_random(&mut raw).is_err() {
            return self.auth_failed(id);
        }
        let Ok((session, server_first)) = ServerSession::start(
            &client_first,
            |name| users.lookup(name),
            &base64_encode(&raw),
        ) else {
            return self.auth_failed(id);
        };
        let write = shared.cfg.write_timeout;
        self.send(id, &Response::AuthReply { data: server_first }, write)?;
        // read before finish() takes the session; an unknown name never
        // gets past finish()
        let readonly = users.is_readonly(session.user());
        let (id, client_final) = self.auth_frame(shared, deadline)?;
        match session.finish(&client_final) {
            Ok(server_final) => {
                self.send(id, &Response::AuthReply { data: server_final }, write)?;
                Ok(readonly)
            }
            Err(_) => self.auth_failed(id),
        }
    }

    // the next frame, which must be an AUTH, by the handshake deadline
    fn auth_frame(&mut self, shared: &Shared, deadline: Duration) -> Result<(u32, String), Closed> {
        let mut first = [0u8; 1];
        self.read_by(&mut first, deadline)?;
        let (frame, _reserved) =
            match self.read_frame(first[0], MAX_HELLO_FRAME, deadline, shared)? {
                Ok(f) => f,
                Err(e) => return self.fatal(0, e),
            };
        if frame.kind != kind::AUTH {
            return self.fatal(
                frame.id,
                WireError::new(ErrorCode::HANDSHAKE_REQUIRED, "finish logging in first"),
            );
        }
        if frame.flags != 0 {
            return self.fatal(
                frame.id,
                WireError::new(
                    ErrorCode::BAD_REQUEST,
                    format!("flags {:#04x}: none are defined", frame.flags),
                ),
            );
        }
        match Request::decode(frame.kind, &frame.body) {
            Ok(Request::Auth { data }) => Ok((frame.id, data)),
            Ok(_) => unreachable!("an AUTH frame decodes to Auth"),
            Err(e) => self.fatal(frame.id, e),
        }
    }

    // a wrong password and an unknown user look the same, and each guess
    // costs a second while the connection keeps its login slot
    fn auth_failed<T>(&mut self, id: u32) -> Result<T, Closed> {
        self.env.sleep(AUTH_FAILURE_DELAY);
        self.fatal(
            id,
            WireError::new(ErrorCode::AUTH_FAILED, "authentication failed"),
        )
    }
}

fn error(e: WireError) -> Response {
    Response::Error {
        code: e.code,
        message: e.message,
    }
}

fn engine_error(e: io::Error) -> Response {
    // the engine refusing an input (a reserved key, #127) is the request's fault
    let code = if e.kind() == io::ErrorKind::InvalidInput {
        ErrorCode::BAD_REQUEST
    } else {
        ErrorCode::ENGINE
    };
    error(WireError::new(code, e.to_string()))
}

fn index_state_json(d: &crate::docs::IndexDef) -> String {
    use crate::docs::IndexState;
    use crate::json::Value;
    let (state, reason) = match &d.state {
        IndexState::Building => ("building", None),
        IndexState::Ready => ("ready", None),
        IndexState::Failed(r) => ("failed", Some(r.clone())),
        IndexState::Dropping => ("dropping", None),
    };
    let mut m = vec![("state".to_string(), Value::String(state.into()))];
    if let Some(r) = reason {
        m.push(("reason".to_string(), Value::String(r)));
    }
    Value::Object(m).to_json()
}

// FIND's JSON values, parsed: scalars only (the engine checks)
fn find_cond(c: &wire::FindCond) -> Result<crate::docs::Cond, crate::docs::DocError> {
    use crate::docs::{Cond, DocError};
    let parse = |t: &str| {
        crate::json::parse(t, crate::json::Limits::default())
            .map_err(|e| DocError::Invalid(format!("find value: {e}")))
    };
    Ok(match c {
        wire::FindCond::Eq(v) => Cond::Eq(parse(v)?),
        wire::FindCond::Range { lower, upper } => {
            let b = |x: &Option<(String, bool)>| {
                x.as_ref()
                    .map(|(v, inc)| parse(v).map(|v| (v, *inc)))
                    .transpose()
            };
            Cond::Range {
                lower: b(lower)?,
                upper: b(upper)?,
            }
        }
    })
}

fn doc_error(e: crate::docs::DocError) -> Response {
    use crate::docs::DocError;
    let code = match &e {
        DocError::Invalid(_) => ErrorCode::INVALID_DOCUMENT,
        DocError::TooLarge(_) | DocError::BatchTooLarge(_) => ErrorCode::TOO_LARGE,
        DocError::Conflict => ErrorCode::CONFLICT,
        DocError::NotFound => ErrorCode::NOT_FOUND,
        DocError::Building(_) => ErrorCode::INDEX_BUILDING,
        DocError::Io(e) => return engine_error(io::Error::new(e.kind(), e.to_string())),
    };
    error(WireError::new(code, e.to_string()))
}

// a Value response, charged to the budget until sent
fn value_response(shared: &Shared, v: String) -> (Response, Option<Reserved<'_>>) {
    let Some(reserved) = shared.reserve(2 * (v.len() + 64)) else {
        return (busy(), None);
    };
    (Response::Value(Some(v)), Some(reserved))
}

// One page of documents, as Scan's pages: up to `limit` rows within
// MAX_SCAN_BYTES, with `next` (the last id) when there may be more.
fn doc_page(
    db: &Engine,
    coll: &str,
    after: Option<&str>,
    limit: u32,
) -> Result<(Response, usize), crate::docs::DocError> {
    // stored text is already normalized JSON: sent as is. Read up to the
    // byte cap plus one row, which tells whether there may be more
    let docs = db.doc_scan_text(coll, after, limit as usize + 1, MAX_SCAN_BYTES)?;
    let mut rows = Vec::new();
    let mut bytes = 0;
    let mut more = false;
    for (id, text) in docs {
        let size = id.len() + text.len() + ROW_OVERHEAD;
        if rows.len() == limit as usize || (!rows.is_empty() && bytes + size > MAX_SCAN_BYTES) {
            more = true;
            break;
        }
        bytes += size;
        rows.push((id, text));
    }
    let next = if more {
        rows.last().map(|(id, _)| id.clone())
    } else {
        None
    };
    Ok((Response::Rows { rows, next }, bytes))
}

fn graph_error(e: crate::graph::GraphError) -> Response {
    use crate::graph::GraphError;
    let code = match &e {
        GraphError::Invalid(_) => ErrorCode::INVALID_DOCUMENT,
        GraphError::NotFound(_) => ErrorCode::NOT_FOUND,
        GraphError::TooLarge(_) => ErrorCode::TOO_LARGE,
        GraphError::Io(e) => return engine_error(io::Error::new(e.kind(), e.to_string())),
    };
    error(WireError::new(code, e.to_string()))
}

// properties arrive as JSON text: an object within the document limits
fn graph_props(text: &str) -> Result<crate::json::Value, crate::graph::GraphError> {
    crate::json::parse(text, crate::json::Limits::default())
        .map_err(|e| crate::graph::GraphError::Invalid(format!("properties: {e}")))
}

// One page of a node's edges, as DocScan's pages: up to `limit` rows of
// (`<label>\0<id>`, properties) within MAX_SCAN_BYTES (row_bytes counts a
// row as exactly its wire size), with `next` (the last row's key) when
// another row exists.
fn neighbours_page(
    db: &Engine,
    graph: &str,
    id: &str,
    out: bool,
    label: Option<&str>,
    after: Option<&str>,
    limit: u32,
) -> Result<(Response, usize), crate::graph::GraphError> {
    use crate::graph::{Dir, GraphError};
    let after = match after {
        None => None,
        Some(a) => match a.split_once('\0') {
            Some((l, i)) if !i.contains('\0') => Some((l, i)),
            _ => {
                return Err(GraphError::Invalid(
                    "a neighbours cursor is a row's key: <label>, NUL, <id>".into(),
                ))
            }
        },
    };
    let dir = if out { Dir::Out } else { Dir::In };
    let limit = limit.min(MAX_SCAN_ROWS) as usize;
    let (rows, bytes, more) =
        db.graph_neighbour_rows(graph, id, dir, label, after, limit, MAX_SCAN_BYTES)?;
    let page: Vec<(String, String)> = rows
        .into_iter()
        .map(|(l, other, props)| (format!("{l}\0{other}"), props))
        .collect();
    let next = if more {
        page.last().map(|(k, _)| k.clone())
    } else {
        None
    };
    Ok((Response::Rows { rows: page, next }, bytes))
}

// Whether the client hung up while its query ran. The stream is asked before
// the flag: shutdown() sets the flag, then ends the reading side, so an end
// it caused always finds the flag set and the answer is still sent. A stream
// that can't be asked may be stuck nonblocking, so it's given up either way.
fn client_left(stream: &dyn EnvStream, stop: &AtomicBool) -> bool {
    match stream.peer_closed() {
        Ok(closed) => closed && !stop.load(Ordering::SeqCst),
        Err(_) => true,
    }
}

fn busy() -> Response {
    error(WireError::new(
        ErrorCode::BUSY,
        "server out of memory budget",
    ))
}

// Runs a request. A response that holds a value or rows comes with the
// budget it is charged to, which the caller keeps until it has been sent:
// twice its size, for the response and its encoded frame.
// `readonly`: the user may not write. Request::is_write has already refused
// every write it can see from the request alone; SQL is checked again here
// on the parsed statement.
fn execute<'s>(
    shared: &'s Shared,
    req: Request,
    readonly: bool,
    cancelled: &dyn Fn() -> bool,
) -> (Response, Option<Reserved<'s>>) {
    let db = &shared.engine;
    let response = match req {
        Request::Hello { .. } => error(WireError::new(
            ErrorCode::BAD_REQUEST,
            "Hello only opens a connection",
        )),
        Request::Auth { .. } => error(WireError::new(
            ErrorCode::BAD_REQUEST,
            "Auth only during the handshake, between Hello and Welcome",
        )),
        Request::Sql { statement, params } => {
            let Some(mut reserved) = shared.reserve(2 * MAX_RESPONSE_FRAME as usize) else {
                return (busy(), None);
            };
            let result = match crate::json::parse(&params, Default::default()) {
                Ok(crate::json::Value::Array(values)) => {
                    db.sql_until(&statement, &values, readonly, cancelled)
                }
                _ => Err(SqlError::Other(
                    "SQL parameters must be a JSON array".into(),
                )),
            };
            return match result {
                Ok(v) => {
                    reserved.shrink_to(2 * (v.len() + 64));
                    (Response::Value(Some(v)), Some(reserved))
                }
                Err(SqlError::ReadOnly) => (
                    error(WireError::new(
                        ErrorCode::READ_ONLY,
                        "this user is read-only; the statement writes and was not run",
                    )),
                    None,
                ),
                Err(SqlError::Other(e)) => (error(WireError::new(ErrorCode::BAD_REQUEST, e)), None),
            };
        }
        Request::Ping => Response::Pong,
        Request::Get { key } => match db.get(&key) {
            Ok(Some(v)) => {
                let Some(reserved) = shared.reserve(2 * (v.len() + 64)) else {
                    return (busy(), None);
                };
                return (Response::Value(Some(v)), Some(reserved));
            }
            Ok(None) => Response::Value(None),
            Err(e) => engine_error(e),
        },
        Request::Put { key, value } => db
            .put(&key, &value)
            .map_or_else(engine_error, |()| Response::Ok),
        Request::Delete { key } => db.delete(&key).map_or_else(engine_error, |()| Response::Ok),
        Request::WriteBatch { ops } => match db.write_ops(&ops) {
            Ok(()) => Response::Ok,
            Err(e) => {
                // the code of what went wrong, the message naming the operation
                let message = e.to_string();
                match doc_error(e.error) {
                    Response::Error { code, .. } => Response::Error { code, message },
                    r => r,
                }
            }
        },
        Request::DocInsert { coll, id, doc } => {
            match crate::docs::parse_document(&doc).and_then(|d| db.doc_insert(&coll, &id, &d)) {
                Ok(()) => Response::Ok,
                Err(e) => doc_error(e),
            }
        }
        Request::DocReplace { coll, id, doc } => {
            match crate::docs::parse_document(&doc).and_then(|d| db.doc_replace(&coll, &id, &d)) {
                Ok(()) => Response::Ok,
                Err(e) => doc_error(e),
            }
        }
        Request::DocUpsert { coll, id, doc } => {
            match crate::docs::parse_document(&doc).and_then(|d| db.doc_upsert(&coll, &id, &d)) {
                Ok(()) => Response::Ok,
                Err(e) => doc_error(e),
            }
        }
        Request::DocDelete { coll, id } => match db.doc_delete(&coll, &id) {
            Ok(true) => Response::Ok,
            Ok(false) => error(WireError::new(
                ErrorCode::NOT_FOUND,
                "no document with that id",
            )),
            Err(e) => doc_error(e),
        },
        Request::DocGet { coll, id } => match db.doc_get(&coll, &id) {
            Ok(Some(v)) => return value_response(shared, v.to_json()),
            Ok(None) => Response::Value(None),
            Err(e) => doc_error(e),
        },
        Request::DocPatch { coll, id, patch } => {
            // reserved before the write, for the largest answer: BUSY must
            // mean the patch didn't happen
            let Some(mut reserved) = shared.reserve(2 * (crate::docs::MAX_DOC_LEN + 64)) else {
                return (busy(), None);
            };
            return match crate::docs::parse_document(&patch)
                .and_then(|p| db.doc_patch(&coll, &id, &p))
            {
                Ok(v) => {
                    let text = v.to_json();
                    reserved.shrink_to(2 * (text.len() + 64));
                    (Response::Value(Some(text)), Some(reserved))
                }
                Err(e) => (doc_error(e), None),
            };
        }
        Request::DocScan { coll, after, limit } => {
            let Some(mut reserved) = shared.reserve(2 * MAX_RESPONSE_FRAME as usize) else {
                return (busy(), None);
            };
            return match doc_page(db, &coll, after.as_deref(), limit.min(MAX_SCAN_ROWS)) {
                Ok((response, bytes)) => {
                    reserved.shrink_to(2 * (bytes + 64));
                    (response, Some(reserved))
                }
                Err(e) => (doc_error(e), None),
            };
        }
        Request::CreateIndex { coll, path } => match db.create_index(&coll, &path) {
            Ok(()) => Response::Ok,
            Err(e) => doc_error(e),
        },
        Request::DropIndex { coll, path } => match db.drop_index(&coll, &path) {
            Ok(()) => Response::Ok,
            Err(e) => doc_error(e),
        },
        Request::Indexes { coll } => match db.indexes(&coll) {
            // at most 16 indexes: a small answer
            Ok(defs) => Response::Rows {
                rows: defs
                    .into_iter()
                    .map(|d| (d.path.clone(), index_state_json(&d)))
                    .collect(),
                next: None,
            },
            Err(e) => doc_error(e),
        },
        Request::Find {
            coll,
            path,
            cond,
            after,
            limit,
        } => {
            // the page, the row read past it and the index keys collected
            let budget = 2 * MAX_RESPONSE_FRAME as usize + crate::docs::index::FIND_MAX_KEY_BYTES;
            let Some(mut reserved) = shared.reserve(budget) else {
                return (busy(), None);
            };
            let found = find_cond(&cond).and_then(|c| {
                db.find(
                    &coll,
                    &path,
                    &c,
                    after.as_deref(),
                    limit.min(MAX_SCAN_ROWS) as usize,
                    MAX_SCAN_BYTES,
                )
            });
            return match found {
                Ok(page) => {
                    let bytes: usize = page.rows.iter().map(|(i, t)| i.len() + t.len() + 64).sum();
                    reserved.shrink_to(2 * bytes);
                    (
                        Response::Rows {
                            rows: page.rows,
                            next: page.next,
                        },
                        Some(reserved),
                    )
                }
                Err(e) => (doc_error(e), None),
            };
        }
        Request::Collections { after, limit } => {
            let limit = limit.min(MAX_SCAN_ROWS) as usize;
            match db.collections_after(after.as_deref(), limit + 1) {
                Ok(mut names) => {
                    // at most 1000 names of 64 bytes: well inside a frame
                    let more = names.len() > limit;
                    names.truncate(limit);
                    let next = if more { names.last().cloned() } else { None };
                    Response::Rows {
                        rows: names.into_iter().map(|n| (n, String::new())).collect(),
                        next,
                    }
                }
                Err(e) => doc_error(e),
            }
        }
        Request::GraphAddNode { graph, id, props } => {
            match graph_props(&props).and_then(|p| db.graph_add_node(&graph, &id, &p)) {
                Ok(()) => Response::Ok,
                Err(e) => graph_error(e),
            }
        }
        Request::GraphNode { graph, id } => match db.graph_node(&graph, &id) {
            Ok(Some(v)) => return value_response(shared, v.to_json()),
            Ok(None) => Response::Value(None),
            Err(e) => graph_error(e),
        },
        Request::GraphRemoveNode { graph, id } => match db.graph_remove_node(&graph, &id) {
            Ok(true) => Response::Ok,
            Ok(false) => error(WireError::new(ErrorCode::NOT_FOUND, "no node with that id")),
            Err(e) => graph_error(e),
        },
        Request::GraphAddEdge {
            graph,
            src,
            label,
            dst,
            props,
        } => match graph_props(&props)
            .and_then(|p| db.graph_add_edge(&graph, &src, &label, &dst, &p))
        {
            Ok(()) => Response::Ok,
            Err(e) => graph_error(e),
        },
        Request::GraphEdge {
            graph,
            src,
            label,
            dst,
        } => match db.graph_edge(&graph, &src, &label, &dst) {
            Ok(Some(v)) => return value_response(shared, v.to_json()),
            Ok(None) => Response::Value(None),
            Err(e) => graph_error(e),
        },
        Request::GraphRemoveEdge {
            graph,
            src,
            label,
            dst,
        } => match db.graph_remove_edge(&graph, &src, &label, &dst) {
            Ok(true) => Response::Ok,
            Ok(false) => error(WireError::new(ErrorCode::NOT_FOUND, "no such edge")),
            Err(e) => graph_error(e),
        },
        Request::GraphNeighbours {
            graph,
            id,
            out,
            label,
            after,
            limit,
        } => {
            // while collecting: the page and the one row read past it
            let Some(mut reserved) = shared.reserve(2 * MAX_RESPONSE_FRAME as usize) else {
                return (busy(), None);
            };
            return match neighbours_page(
                db,
                &graph,
                &id,
                out,
                label.as_deref(),
                after.as_deref(),
                limit,
            ) {
                Ok((response, bytes)) => {
                    reserved.shrink_to(2 * (bytes + 64));
                    (response, Some(reserved))
                }
                Err(e) => (graph_error(e), None),
            };
        }
        Request::Graphs { after, limit } => {
            let limit = limit.min(MAX_SCAN_ROWS) as usize;
            match db.graphs_after(after.as_deref(), limit + 1) {
                Ok(mut names) => {
                    // at most 1000 names of 64 bytes: well inside a frame
                    let more = names.len() > limit;
                    names.truncate(limit);
                    let next = if more { names.last().cloned() } else { None };
                    Response::Rows {
                        rows: names.into_iter().map(|n| (n, String::new())).collect(),
                        next,
                    }
                }
                Err(e) => graph_error(e),
            }
        }
        Request::GraphNodes {
            graph,
            after,
            limit,
        } => {
            let Some(mut reserved) = shared.reserve(2 * MAX_RESPONSE_FRAME as usize) else {
                return (busy(), None);
            };
            let limit = limit.min(MAX_SCAN_ROWS) as usize;
            return match db.graph_node_rows(&graph, after.as_deref(), limit, MAX_SCAN_BYTES) {
                Ok((rows, bytes, more)) => {
                    let next = if more {
                        rows.last().map(|(id, _)| id.clone())
                    } else {
                        None
                    };
                    reserved.shrink_to(2 * (bytes + 64));
                    (Response::Rows { rows, next }, Some(reserved))
                }
                Err(e) => (graph_error(e), None),
            };
        }
        Request::GraphTraverse {
            graph,
            start,
            hops,
            mode,
            filter,
            max_visits,
            max_results,
            timeout_ms,
            max_result_bytes,
        } => {
            // the answer is at most one response frame, charged twice
            let Some(mut reserved) = shared.reserve(2 * MAX_RESPONSE_FRAME as usize) else {
                return (busy(), None);
            };
            let clamp = |asked: u32, cap: u32| if asked == 0 { cap } else { asked.min(cap) };
            let max_visits = clamp(max_visits, TRAVERSE_MAX_VISITS);
            let max_results = clamp(max_results, TRAVERSE_MAX_RESULTS);
            let timeout_ms = clamp(timeout_ms, TRAVERSE_TIMEOUT_MS);
            let max_result_bytes = clamp(max_result_bytes, TRAVERSE_MAX_RESULT_BYTES);
            let filter = match filter {
                None => None,
                Some((field, equals)) => {
                    match crate::json::parse(&equals, crate::json::Limits::default()) {
                        Ok(v) => Some(crate::graph::traverse::PropFilter { field, equals: v }),
                        Err(e) => {
                            return (
                                graph_error(crate::graph::GraphError::Invalid(format!(
                                    "filter value: {e}"
                                ))),
                                None,
                            )
                        }
                    }
                }
            };
            let t = crate::graph::traverse::Traversal {
                start,
                hops,
                mode,
                filter,
                limits: crate::graph::traverse::Limits {
                    max_visits: max_visits as usize,
                    max_results: max_results as usize,
                    timeout: Duration::from_millis(timeout_ms as u64),
                    max_result_bytes: max_result_bytes as usize,
                },
            };
            return match db.graph_traverse(&graph, &t) {
                Ok(done) => {
                    let (reply, bytes) = traversal_reply(
                        done,
                        [max_visits, max_results, timeout_ms, max_result_bytes],
                        MAX_RESPONSE_FRAME as usize - wire::HEADER_LEN,
                    );
                    reserved.shrink_to(2 * (bytes + 64));
                    (Response::Traversal(reply), Some(reserved))
                }
                Err(e) => (graph_error(e), None),
            };
        }
        Request::Scan { start, end, limit } => {
            // while collecting: the page and the one row read past it
            let Some(mut reserved) = shared.reserve(2 * MAX_RESPONSE_FRAME as usize) else {
                return (busy(), None);
            };
            let page = scan_page(
                db,
                start.as_deref(),
                end.as_deref(),
                limit.min(MAX_SCAN_ROWS),
            );
            return match page {
                Ok((response, bytes)) => {
                    reserved.shrink_to(2 * (bytes + 64));
                    (response, Some(reserved))
                }
                Err(e) => (engine_error(e), None),
            };
        }
    };
    (response, None)
}

// A traversal's answer and its body's size. Paths are kept in order while
// the body stays within `max` bytes; the rest are left out, and the answer
// says truncated, for "size".
fn traversal_reply(
    t: crate::graph::traverse::Traversed,
    [max_visits, max_results, timeout_ms, max_result_bytes]: [u32; 4],
    max: usize,
) -> (wire::TraverseReply, usize) {
    use crate::graph::traverse::Stop;
    use wire::TraverseStop;
    let mut bytes = wire::TRAVERSAL_FIXED + t.hops.len() * wire::TRAVERSAL_HOP;
    let mut paths = Vec::with_capacity(t.paths.len());
    let mut cut = false;
    for p in t.paths {
        let len = wire::traversal_path_len(&p);
        if bytes + len > max {
            cut = true;
            break;
        }
        bytes += len;
        paths.push(p);
    }
    let reason = if cut {
        Some(TraverseStop::Size)
    } else {
        t.reason.map(|r| match r {
            Stop::Visits => TraverseStop::Visits,
            Stop::Results => TraverseStop::Results,
            Stop::Timeout => TraverseStop::Timeout,
        })
    };
    let reply = wire::TraverseReply {
        paths,
        hops: t.hops,
        visits: t.visits as u64,
        truncated: t.truncated || cut,
        reason,
        stopped_at: t.stopped_at.map(|d| d as u32),
        max_visits,
        max_results,
        timeout_ms,
        max_result_bytes,
    };
    (reply, bytes)
}

// One page and its size in bytes, collected under the read lock, which is
// released on return: the caller writes to the socket with no lock held.
fn scan_page(
    db: &Engine,
    start: Option<&str>,
    end: Option<&str>,
    limit: u32,
) -> io::Result<(Response, usize)> {
    let scan = db.scan_range(start, end)?;
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut bytes = 0;
    let mut next = None;
    for entry in scan.iter()? {
        let (k, v) = entry?;
        let size = k.len() + v.len() + ROW_OVERHEAD;
        // Full page: another row exists, so the client gets a cursor just
        // past the last one returned. A row that would take the page past
        // MAX_SCAN_BYTES starts the next page, unless this one is empty: a
        // page always holds a row, and one row fits MAX_RESPONSE_FRAME.
        if rows.len() as u32 == limit || (!rows.is_empty() && bytes + size > MAX_SCAN_BYTES) {
            let (last, _) = rows.last().expect("a full page holds a row");
            let cursor = format!("{last}\0");
            bytes += cursor.len();
            next = Some(cursor);
            break;
        }
        bytes += size;
        rows.push((k, v));
    }
    Ok((Response::Rows { rows, next }, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    // A stream whose peer_closed answers `closed`, after a server shutdown
    // has begun if `stopping` is given.
    struct Fake<'a> {
        closed: Option<bool>,
        stopping: Option<&'a AtomicBool>,
    }
    impl io::Read for Fake<'_> {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            unreachable!()
        }
    }
    impl Write for Fake<'_> {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            unreachable!()
        }
        fn flush(&mut self) -> io::Result<()> {
            unreachable!()
        }
    }
    impl EnvStream for Fake<'_> {
        fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> {
            unreachable!()
        }
        fn set_write_timeout(&self, _: Option<Duration>) -> io::Result<()> {
            unreachable!()
        }
        fn shutdown(&self) -> io::Result<()> {
            unreachable!()
        }
        fn shutdown_read(&self) -> io::Result<()> {
            unreachable!()
        }
        fn peer_closed(&self) -> io::Result<bool> {
            if let Some(stop) = self.stopping {
                stop.store(true, Ordering::SeqCst);
            }
            self.closed.ok_or_else(|| io::ErrorKind::Other.into())
        }
        fn try_clone(&self) -> io::Result<Box<dyn EnvStream>> {
            unreachable!()
        }
        fn peer_addr(&self) -> io::Result<SocketAddr> {
            unreachable!()
        }
    }

    #[test]
    fn a_shutdown_that_ends_the_stream_is_not_a_client_leaving() {
        let stop = AtomicBool::new(false);
        let left = |closed, stopping| client_left(&Fake { closed, stopping }, &stop);
        assert!(!left(Some(false), None));
        assert!(left(Some(true), None));
        assert!(left(None, None), "a stream that can't be asked is given up");
        // shutdown() begins between the caller's check and the peek
        assert!(!left(Some(true), Some(&stop)));
        assert!(left(None, Some(&stop)), "even while stopping");
    }
}
