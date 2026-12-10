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
//! There is no authentication or encryption yet, so by default the server
//! refuses to listen on anything but a loopback address.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::engine::Engine;
use crate::env::{EnvListener, EnvRef, EnvStream, EnvThread};
use crate::wire::{
    self, kind, ErrorCode, Request, Response, WireError, HEADER_LEN, MAX_FRAME, MAX_HELLO_FRAME,
    MAX_SCAN_BYTES, MAX_SCAN_ROWS, VERSION,
};

/// Server settings. [`ServerConfig::default`] listens on 127.0.0.1:7878.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub listen: SocketAddr,
    /// Listen on a non-loopback address even though there is no
    /// authentication or encryption yet: anyone who can reach the port can
    /// read and write everything.
    pub allow_remote: bool,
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
            allow_remote: false,
            max_connections: 256,
            memory_budget: 512 << 20,
            handshake_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(300),
            frame_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(10),
        }
    }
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
    conns: Mutex<Conns>,
    budget: Mutex<usize>,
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
        if !cfg.allow_remote && !cfg.listen.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing to listen on {}: the server has no authentication or \
                     encryption yet, so it only listens on loopback addresses unless \
                     allow_remote is set",
                    cfg.listen
                ),
            ));
        }
        let listener = env.listen(cfg.listen)?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            engine,
            env: env.clone(),
            budget: Mutex::new(cfg.memory_budget),
            cfg,
            stop: AtomicBool::new(false),
            conns: Mutex::new(Conns::default()),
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

    /// Stops the server: no new connections, every open one closed once its
    /// current request is answered, every thread joined. Safe to call twice.
    pub fn shutdown(&self) {
        let Some(accept) = lock(&self.accept).take() else {
            return;
        };
        self.shared.stop.store(true, Ordering::SeqCst);
        // accept() can't be interrupted: connect once to wake it
        let wake = match self.addr.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => {
                SocketAddr::from((Ipv4Addr::LOCALHOST, self.addr.port()))
            }
            IpAddr::V6(ip) if ip.is_unspecified() => {
                SocketAddr::from((Ipv6Addr::LOCALHOST, self.addr.port()))
            }
            _ => self.addr,
        };
        let _ = self.shared.env.connect(wake, Duration::from_secs(1));
        // wakes every connection blocked in a read; one in an engine call
        // finishes it first and then fails to write or read
        for stream in lock(&self.shared.conns).open.values() {
            let _ = stream.shutdown();
        }
        let _ = accept.join();
        // the accept thread is gone, so no thread is added after this
        let threads = std::mem::take(&mut lock(&self.shared.conns).threads);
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
            return;
        }
        match accepted {
            Ok((stream, _peer)) => admit(shared, stream),
            // out of file descriptors and the like: back off, don't spin
            Err(_) => shared.env.sleep(Duration::from_millis(50)),
        }
    }
}

fn admit(shared: &Arc<Shared>, stream: Box<dyn EnvStream>) {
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
        let Ok(handle) = stream.try_clone() else {
            drop(conns);
            return join_all(done);
        };
        let id = conns.next_id;
        conns.next_id += 1;
        conns.open.insert(id, handle);
        let s = shared.clone();
        let body = Box::new(move || serve(&s, id, stream));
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

fn serve(shared: &Arc<Shared>, id: u64, stream: Box<dyn EnvStream>) {
    let mut conn = Conn {
        stream,
        env: shared.env.clone(),
    };
    // A panic is a bug, but it closes only this connection. One inside an
    // engine call that held the engine's lock poisons it, and every later
    // request then gets an engine error.
    let outcome = catch_unwind(AssertUnwindSafe(|| conn.run(shared)));
    if outcome.is_err() {
        eprintln!("youdaheDB server: a connection panicked and was closed");
    }
    let _ = conn.stream.shutdown();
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

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        *lock(self.budget) += self.n;
    }
}

struct Conn {
    stream: Box<dyn EnvStream>,
    env: EnvRef,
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
        let frame = match self.read_frame(first[0], MAX_HELLO_FRAME, deadline, shared)? {
            Ok(f) => f,
            Err(e) => return self.fatal(0, e),
        };
        if frame.kind != kind::HELLO {
            return self.fatal(
                frame.id,
                WireError::new(ErrorCode::HANDSHAKE_REQUIRED, "send Hello first"),
            );
        }
        match Request::decode(frame.kind, &frame.body) {
            Ok(Request::Hello {
                min_version,
                max_version,
                mechanism,
                ..
            }) => {
                if min_version > VERSION || max_version < VERSION {
                    return self.fatal(
                        frame.id,
                        WireError::new(
                            ErrorCode::UNSUPPORTED_VERSION,
                            format!(
                                "server speaks version {VERSION} only; client asked for \
                                 {min_version} to {max_version}"
                            ),
                        ),
                    );
                }
                if mechanism != "NONE" {
                    return self.fatal(
                        frame.id,
                        WireError::new(
                            ErrorCode::AUTH_FAILED,
                            format!("mechanism {mechanism:?} is not offered; only NONE"),
                        ),
                    );
                }
            }
            Ok(_) => unreachable!("a HELLO frame decodes to Hello"),
            Err(e) => return self.fatal(frame.id, e),
        }
        let welcome = Response::Welcome {
            version: VERSION,
            capabilities: 0,
        };
        self.send(frame.id, &welcome, cfg.write_timeout)?;

        loop {
            if shared.stop.load(Ordering::SeqCst) {
                return self.fatal(
                    0,
                    WireError::new(ErrorCode::SHUTTING_DOWN, "server stopping"),
                );
            }
            let idle = self.env.now() + cfg.idle_timeout;
            if self.read_by(&mut first, idle).is_err() {
                return Err(Closed); // left, went idle too long, or shut down
            }
            let deadline = self.env.now() + cfg.frame_timeout;
            let frame = match self.read_frame(first[0], MAX_FRAME, deadline, shared)? {
                Ok(f) => f,
                // a bad length, or a body that didn't fit the budget and was
                // never read: either way the stream is out of step
                Err(e) => return self.fatal(0, e),
            };
            let response = if frame.flags != 0 {
                error(WireError::new(
                    ErrorCode::BAD_REQUEST,
                    format!("flags {:#04x}: none are defined", frame.flags),
                ))
            } else {
                match Request::decode(frame.kind, &frame.body) {
                    Ok(req) => {
                        drop(frame.body);
                        execute(shared, req)
                    }
                    Err(e) => error(e),
                }
            };
            self.send(frame.id, &response, cfg.write_timeout)?;
        }
    }

    // Reads the rest of a frame whose first byte is `first`. A frame whose
    // length is bad or whose body doesn't fit the budget comes back as a
    // WireError: the caller answers it and closes.
    fn read_frame(
        &mut self,
        first: u8,
        max: u32,
        deadline: Duration,
        shared: &Shared,
    ) -> Result<Result<wire::Frame, WireError>, Closed> {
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
        // frames is refused, not buffered
        let Some(_reserved) = shared.reserve(body_len) else {
            return Ok(Err(WireError::new(
                ErrorCode::BUSY,
                "server out of memory budget",
            )));
        };
        let mut body = vec![0u8; body_len];
        self.read_by(&mut body, deadline)?;
        Ok(Ok(wire::Frame {
            kind: header[0],
            flags: header[1],
            id: u32::from_le_bytes(header[2..6].try_into().unwrap()),
            body,
        }))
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
    fn fatal(&mut self, id: u32, e: WireError) -> Result<(), Closed> {
        let _ = self.send(id, &error(e), Duration::from_secs(1));
        Err(Closed)
    }
}

fn error(e: WireError) -> Response {
    Response::Error {
        code: e.code,
        message: e.message,
    }
}

fn engine_error(e: io::Error) -> Response {
    error(WireError::new(ErrorCode::ENGINE, e.to_string()))
}

fn execute(shared: &Shared, req: Request) -> Response {
    let db = &shared.engine;
    match req {
        Request::Hello { .. } => error(WireError::new(
            ErrorCode::BAD_REQUEST,
            "Hello only opens a connection",
        )),
        Request::Ping => Response::Pong,
        Request::Get { key } => db.get(&key).map_or_else(engine_error, Response::Value),
        Request::Put { key, value } => db
            .put(&key, &value)
            .map_or_else(engine_error, |()| Response::Ok),
        Request::Delete { key } => db.delete(&key).map_or_else(engine_error, |()| Response::Ok),
        Request::Scan { start, end, limit } => {
            let Some(_reserved) = shared.reserve(MAX_SCAN_BYTES) else {
                return error(WireError::new(
                    ErrorCode::BUSY,
                    "server out of memory budget",
                ));
            };
            scan_page(
                db,
                start.as_deref(),
                end.as_deref(),
                limit.min(MAX_SCAN_ROWS),
            )
            .unwrap_or_else(engine_error)
        }
    }
}

// One page, collected under the read lock, which is released on return:
// the caller writes to the socket with no lock held.
fn scan_page(
    db: &Engine,
    start: Option<&str>,
    end: Option<&str>,
    limit: u32,
) -> io::Result<Response> {
    let scan = db.scan_range(start, end)?;
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut bytes = 0;
    let mut next = None;
    for entry in scan.iter()? {
        let (k, v) = entry?;
        // full page: there is at least one more row, starting just after
        // the last one returned
        if rows.len() as u32 == limit || bytes >= MAX_SCAN_BYTES {
            let (last, _) = rows.last().expect("a full page holds a row");
            next = Some(format!("{last}\0"));
            break;
        }
        bytes += k.len() + v.len();
        rows.push((k, v));
    }
    Ok(Response::Rows { rows, next })
}
