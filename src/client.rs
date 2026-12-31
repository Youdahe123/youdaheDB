//! The Rust client (#20): connect, the five operations, a connection
//! pool, typed errors, and retry with backoff.
//!
//! ```
//! # use youdaheDB::{Engine, server::{Server, ServerConfig}, env::std_env};
//! # let dir = std::env::temp_dir().join(format!("ydb-doc-client-{}", std::process::id()));
//! # let engine = Engine::open(dir.to_str().unwrap()).unwrap();
//! # let server = Server::start(engine, &std_env(), ServerConfig {
//! #     listen: "127.0.0.1:0".parse().unwrap(), ..ServerConfig::default() }).unwrap();
//! # let addr = server.local_addr();
//! use youdaheDB::client::Client;
//!
//! let mut db = Client::connect(addr)?;
//! db.put("user:1", "ada")?;
//! db.put("user:2", "grace")?;
//! assert_eq!(db.get("user:1")?.as_deref(), Some("ada"));
//!
//! for row in db.scan("user:".."user;") {
//!     let (key, value) = row?;
//!     println!("{key} = {value}");
//! }
//! db.delete("user:1")?;
//! # server.shutdown();
//! # drop(server);
//! # let _ = std::fs::remove_dir_all(&dir);
//! # Ok::<(), youdaheDB::client::Error>(())
//! ```
//!
//! With a users file on the server, log in with
//! [`Options::login`] and [`Client::connect_with`]. A [`Pool`] shares
//! connections between threads.
//!
//! **Retries.** Every operation is idempotent, so a transient failure
//! (the network, `BUSY`, `SHUTTING_DOWN`) is retried on a new connection,
//! after a random wait that doubles each time ([`Retry`]). One thing to
//! know: a PUT, DELETE or batch whose answer was lost may have happened. Retrying
//! it then writes again, and that can overwrite a newer value another
//! client wrote in between.

mod batch;
mod pool;

pub use crate::wire::FindCond;
pub use batch::Batch;
pub use pool::{Pool, PooledClient};

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::ops::{Range, RangeFrom, RangeFull, RangeTo};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::crypto::{base64_encode, pbkdf2_hmac_sha256, DIGEST_LEN};
use crate::env::{std_env, EnvRef, EnvStream};
use crate::scram::{AuthError, ClientSession, MECHANISM, MIN_ITERATIONS};
use crate::wire::{
    self, kind, ErrorCode, Request, Response, MAX_KEY_LEN, MAX_RESPONSE_FRAME, MAX_SCAN_ROWS,
    MAX_VALUE_LEN, MIN_VERSION, VERSION,
};

/// What went wrong.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Connecting, reading or writing failed or timed out, or the server
    /// closed the connection. Transient: retried.
    Network(io::Error),
    /// The server's bytes made no sense: a bad frame, an answer to the
    /// wrong request, or a login that didn't prove it was the real server.
    /// Never retried.
    Protocol(String),
    /// The server answered with an error. `BUSY` and `SHUTTING_DOWN` are
    /// transient; the rest (`AUTH_FAILED`, `ENGINE`, ...) are not.
    Server { code: ErrorCode, message: String },
    /// Refused before sending: a key or value over the limits, a bad user
    /// name, a scan limit of 0.
    InvalidInput(String),
    /// Every connection in the [`Pool`] stayed in use past the checkout
    /// timeout. Not retried.
    PoolExhausted,
}

impl Error {
    /// Whether retrying on a new connection may succeed.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Network(_) => true,
            Error::Server { code, .. } => {
                *code == ErrorCode::BUSY || *code == ErrorCode::SHUTTING_DOWN
            }
            _ => false,
        }
    }

    /// The server's error code, if the server sent one.
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Error::Server { code, .. } => Some(*code),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Network(e) => write!(f, "network: {e}"),
            Error::Protocol(m) => write!(f, "protocol: {m}"),
            Error::Server { code, message } => write!(f, "server error {}: {message}", code.0),
            Error::InvalidInput(m) => write!(f, "invalid input: {m}"),
            Error::PoolExhausted => write!(f, "every pooled connection stayed in use"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Network(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        // read_frame reports a bad or oversized frame as InvalidData: the
        // stream can't be trusted, and retrying won't fix the server
        if e.kind() == io::ErrorKind::InvalidData {
            Error::Protocol(e.to_string())
        } else {
            Error::Network(e)
        }
    }
}

impl From<AuthError> for Error {
    fn from(e: AuthError) -> Error {
        Error::Protocol(format!("login: {}", e.0))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// How often and how patiently to retry a transient failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Retry {
    /// Tries in all, the first included. 1 never retries.
    pub attempts: u32,
    /// The wait before the first retry is random in `[0, base]`; it
    /// doubles each retry...
    pub base: Duration,
    /// ...up to this.
    pub max: Duration,
}

impl Retry {
    /// Try once.
    pub fn none() -> Retry {
        Retry {
            attempts: 1,
            ..Retry::default()
        }
    }

    fn wait(&self, env: &EnvRef, retry: u32) -> Duration {
        let cap = self
            .base
            .saturating_mul(1u32 << retry.min(20))
            .min(self.max);
        // full jitter: clients that failed together don't retry together
        let nanos = cap.as_nanos() as u64;
        Duration::from_nanos(env.next_u64() % nanos.saturating_add(1))
    }
}

impl Default for Retry {
    fn default() -> Retry {
        Retry {
            // waits of up to 0.1, 0.2, 0.4 and 0.8 s: rides out a restart
            // of about a second and a half
            attempts: 5,
            base: Duration::from_millis(100),
            max: Duration::from_secs(2),
        }
    }
}

/// How to connect. Cheap to clone: clones share the cached login key.
#[derive(Clone)]
pub struct Options {
    env: EnvRef,
    login: Option<Arc<Login>>,
    connect_timeout: Duration,
    io_timeout: Duration,
    min_iterations: u32,
    max_iterations: u32,
    retry: Retry,
    checkout_timeout: Duration,
    max_idle: Duration,
}

struct Login {
    user: String,
    password: String,
    // the one salted password computed so far: a pool of connections runs
    // PBKDF2 once, and a server changing salts can't grow it
    salted: Mutex<Option<Salted>>,
}

struct Salted {
    salt: Vec<u8>,
    iterations: u32,
    key: [u8; DIGEST_LEN],
}

impl fmt::Debug for Options {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Options")
            .field("user", &self.login.as_ref().map(|l| &l.user))
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .field("min_iterations", &self.min_iterations)
            .field("max_iterations", &self.max_iterations)
            .field("retry", &self.retry)
            .field("checkout_timeout", &self.checkout_timeout)
            .field("max_idle", &self.max_idle)
            .finish_non_exhaustive()
    }
}

impl Default for Options {
    fn default() -> Options {
        Options::new()
    }
}

impl Options {
    pub fn new() -> Options {
        Options {
            env: std_env(),
            login: None,
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(10),
            min_iterations: MIN_ITERATIONS,
            max_iterations: 1_000_000,
            retry: Retry::default(),
            checkout_timeout: Duration::from_secs(5),
            // the server closes a connection idle for 300 s
            max_idle: Duration::from_secs(240),
        }
    }

    /// Log in with SCRAM-SHA-256. Without this the client asks for `NONE`.
    pub fn login(mut self, user: &str, password: &str) -> Options {
        self.login = Some(Arc::new(Login {
            user: user.to_string(),
            password: password.to_string(),
            salted: Mutex::new(None),
        }));
        self
    }

    /// Time to open the TCP connection, per address tried (5 s).
    pub fn connect_timeout(mut self, d: Duration) -> Options {
        self.connect_timeout = d;
        self
    }

    /// Time for one whole request and its answer, and for the handshake
    /// (10 s). A deadline, not an idle timeout: a server that trickles
    /// bytes is cut off.
    pub fn io_timeout(mut self, d: Duration) -> Options {
        self.io_timeout = d;
        self
    }

    /// Most PBKDF2 iterations to compute for a login (1,000,000). A server
    /// asking for more is refused before any work, so a fake one can't
    /// make the client spin.
    pub fn max_iterations(mut self, n: u32) -> Options {
        self.max_iterations = n;
        self
    }

    /// Fewest PBKDF2 iterations to accept (4096, the RFC's floor). Without
    /// TLS an impersonating server sees the client's proof and can guess
    /// passwords against it offline, at whatever count it asked for:
    /// raise this to the count your server's users file uses.
    pub fn min_iterations(mut self, n: u32) -> Options {
        self.min_iterations = n;
        self
    }

    pub fn retry(mut self, r: Retry) -> Options {
        self.retry = r;
        self
    }

    /// [`Pool`] only: how long a checkout waits for a free connection (5 s).
    pub fn checkout_timeout(mut self, d: Duration) -> Options {
        self.checkout_timeout = d;
        self
    }

    /// [`Pool`] only: an idle connection older than this is closed instead
    /// of handed out (240 s, under the server's 300 s idle limit).
    pub fn max_idle(mut self, d: Duration) -> Options {
        self.max_idle = d;
        self
    }

    /// The environment to connect through (the real OS by default).
    pub fn env(mut self, env: EnvRef) -> Options {
        self.env = env;
        self
    }
}

/// Most bytes read from a password file (or stdin) looking for its first
/// line.
pub const MAX_PASSWORD_FILE: u64 = 64 * 1024;

/// Reads a password from the first line of the file at `path` (a trailing
/// `\r` dropped), for `youdahedb-cli` and `youdahedb-mcp`, so a password
/// never has to sit on a command line where `ps` shows it.
///
/// Only a regular file is read: opening a FIFO would block forever. That is
/// checked before opening (so nothing blocks) and again on the open file
/// (so what's checked is what's read). On unix the file must not be
/// readable or writable by group or others (`chmod 600`), and must be the
/// same file (device and inode) before and after opening. At most 64 KiB
/// is read. The error says what was wrong, naming the file; an empty
/// password is an error too.
// a binary helper living in the library: it reads the real file system
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
pub fn read_password_file(path: &std::path::Path) -> io::Result<String> {
    let shown = path.display();
    let named = |e: io::Error| io::Error::new(e.kind(), format!("{shown}: {e}"));
    let not_file = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{shown} is not a regular file"),
        )
    };
    let before = std::fs::metadata(path).map_err(named)?;
    if !before.is_file() {
        return Err(not_file());
    }
    let f = std::fs::File::open(path).map_err(named)?;
    let meta = f.metadata().map_err(named)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if (meta.dev(), meta.ino()) != (before.dev(), before.ino()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{shown} changed while being opened"),
            ));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{shown} is readable by other users; run `chmod 600 {shown}`"),
            ));
        }
    }
    if !meta.is_file() {
        return Err(not_file());
    }
    let mut first = Vec::new();
    io::BufRead::read_until(
        &mut io::BufReader::new(f.take(MAX_PASSWORD_FILE)),
        b'\n',
        &mut first,
    )
    .map_err(named)?;
    let pw = password_line(first, &shown.to_string())?;
    if pw.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the password in {shown} is empty"),
        ));
    }
    Ok(pw)
}

/// The first line of `bytes` (read from `from`), without its `\n` or
/// `\r\n`. Only that line has to be UTF-8: what follows doesn't matter.
pub fn password_line(mut bytes: Vec<u8>, from: &str) -> io::Result<String> {
    if let Some(n) = bytes.iter().position(|&b| b == b'\n') {
        bytes.truncate(n);
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the password in {from} is not UTF-8"),
        )
    })
}

/// One connection, one request at a time. Reconnects (and logs in again)
/// by itself after a failure.
pub struct Client {
    addrs: Vec<SocketAddr>,
    opts: Options,
    stream: Option<Box<dyn EnvStream>>,
    next_id: u32,
    // set from writing a request until its whole answer is read: a client
    // dropped (or panicking) in between holds a stream mid-answer
    in_flight: bool,
    // the protocol version of the current connection
    version: u16,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("addrs", &self.addrs)
            .field("connected", &self.stream.is_some())
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Connects with default [`Options`]: no login, 3 tries.
    pub fn connect(addr: impl ToSocketAddrs) -> Result<Client> {
        Client::connect_with(addr, Options::new())
    }

    /// Connects, and logs in if `opts` has a login. Each address `addr`
    /// resolves to is tried in turn.
    pub fn connect_with(addr: impl ToSocketAddrs, opts: Options) -> Result<Client> {
        let mut c = Client::lazy(resolve(addr)?, opts);
        c.with_retry(|c| c.ensure_connected())?;
        Ok(c)
    }

    /// A client that connects on first use.
    fn lazy(addrs: Vec<SocketAddr>, opts: Options) -> Client {
        Client {
            addrs,
            opts,
            stream: None,
            next_id: 1,
            in_flight: false,
            version: 0,
        }
    }

    /// Interrupts I/O on this connection only. Use one attempt and discard
    /// the client after cancelling. A server newer than 0.1.9 stops a
    /// running SELECT at its next page; other work it has started may finish.
    pub fn interrupt_handle(&self) -> std::io::Result<impl FnOnce() + Send + 'static> {
        let stream = self
            .stream
            .as_ref()
            .ok_or(std::io::ErrorKind::NotConnected)?
            .try_clone()?;
        Ok(move || {
            let _ = stream.shutdown();
        })
    }

    /// The protocol version of the open connection, 0 when not connected.
    /// Documents need version 2, graphs version 3, batches version 4.
    pub fn protocol_version(&self) -> u16 {
        if self.stream.is_some() {
            self.version
        } else {
            0
        }
    }

    /// Execute one SQL statement with a JSON array of positional parameters.
    /// Never replay an ambiguous write after disconnection.
    pub fn sql(&mut self, statement: &str, params: &str) -> Result<String> {
        if statement.len() > 65536 {
            return Err(Error::InvalidInput("SQL exceeds 64 KiB".into()));
        }
        check_json(params)?;
        self.need_v3()?;
        match self.call_once(
            &Request::Sql {
                statement: statement.into(),
                params: params.into(),
            },
            kind::VALUE,
        )? {
            Response::Value(Some(v)) => Ok(v),
            _ => Err(Error::Protocol("expected SQL result".into())),
        }
    }

    /// Adds a JSON document (an object) to a collection; the server answers
    /// once it's durable. Fails with [`ErrorCode::CONFLICT`] if the id
    /// exists. Unlike the other calls, an insert is never sent twice: after a
    /// network error it may or may not have happened, so read it back.
    pub fn insert(&mut self, coll: &str, id: &str, json: &str) -> Result<()> {
        check_doc(coll, Some(id), Some(json))?;
        self.need_v2()?;
        let req = Request::DocInsert {
            coll: coll.into(),
            id: id.into(),
            doc: json.into(),
        };
        self.call_once(&req, kind::OK).map(|_| ())
    }

    /// A document's JSON, or `None`.
    pub fn get_doc(&mut self, coll: &str, id: &str) -> Result<Option<String>> {
        check_doc(coll, Some(id), None)?;
        self.need_v2()?;
        let req = Request::DocGet {
            coll: coll.into(),
            id: id.into(),
        };
        match self.call(&req, kind::VALUE)? {
            Response::Value(v) => Ok(v),
            r => Err(unexpected(&r)),
        }
    }

    /// Replaces a document; [`ErrorCode::NOT_FOUND`] if it doesn't exist.
    pub fn replace(&mut self, coll: &str, id: &str, json: &str) -> Result<()> {
        check_doc(coll, Some(id), Some(json))?;
        self.need_v2()?;
        let req = Request::DocReplace {
            coll: coll.into(),
            id: id.into(),
            doc: json.into(),
        };
        self.call(&req, kind::OK).map(|_| ())
    }

    /// Writes a document whether or not it exists.
    pub fn upsert(&mut self, coll: &str, id: &str, json: &str) -> Result<()> {
        check_doc(coll, Some(id), Some(json))?;
        self.need_v2()?;
        let req = Request::DocUpsert {
            coll: coll.into(),
            id: id.into(),
            doc: json.into(),
        };
        self.call(&req, kind::OK).map(|_| ())
    }

    /// Applies an RFC 7396 merge patch (a JSON object) and returns the
    /// patched document. A merge patch applied twice gives the same result,
    /// so a retry is safe.
    pub fn patch(&mut self, coll: &str, id: &str, patch: &str) -> Result<String> {
        check_doc(coll, Some(id), Some(patch))?;
        self.need_v2()?;
        let req = Request::DocPatch {
            coll: coll.into(),
            id: id.into(),
            patch: patch.into(),
        };
        match self.call(&req, kind::VALUE)? {
            Response::Value(Some(v)) => Ok(v),
            r => Err(unexpected(&r)),
        }
    }

    /// Deletes a document; `false` if it didn't exist. After a retry,
    /// `false` can also mean the first attempt deleted it.
    pub fn delete_doc(&mut self, coll: &str, id: &str) -> Result<bool> {
        check_doc(coll, Some(id), None)?;
        self.need_v2()?;
        let req = Request::DocDelete {
            coll: coll.into(),
            id: id.into(),
        };
        match self.call(&req, kind::OK) {
            Ok(_) => Ok(true),
            Err(Error::Server { code, .. }) if code == ErrorCode::NOT_FOUND => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// One page of at most `limit` documents (capped at 1000) after the id
    /// `after`, as (id, JSON) rows. Pass [`Page::next`] as the next `after`.
    pub fn doc_page(&mut self, coll: &str, after: Option<&str>, limit: u32) -> Result<Page> {
        check_doc(coll, after, None)?;
        self.need_v2()?;
        if limit == 0 {
            return Err(Error::InvalidInput("scan limit must be at least 1".into()));
        }
        let req = Request::DocScan {
            coll: coll.into(),
            after: after.map(str::to_string),
            limit,
        };
        match self.call(&req, kind::ROWS)? {
            Response::Rows { rows, next } => Ok(Page { rows, next }),
            r => Err(unexpected(&r)),
        }
    }

    /// Every document in a collection, in id order, a page at a time.
    pub fn docs(&mut self, coll: &str) -> Docs<'_> {
        Docs {
            client: self,
            coll: coll.to_string(),
            after: None,
            rows: VecDeque::new(),
            done: false,
        }
    }

    /// Every collection that has had a document, in name order.
    pub fn collections(&mut self) -> Result<Vec<String>> {
        self.need_v2()?;
        let mut out: Vec<String> = Vec::new();
        loop {
            let req = Request::Collections {
                after: out.last().cloned(),
                limit: MAX_SCAN_ROWS,
            };
            let (rows, next) = match self.call(&req, kind::ROWS)? {
                Response::Rows { rows, next } => (rows, next),
                r => return Err(unexpected(&r)),
            };
            // names must climb, and the cursor must be the last one of
            // this page, or a bad server could loop us forever
            if rows.is_empty() && next.is_some() {
                return Err(Error::Protocol(
                    "an empty collections page with a cursor".into(),
                ));
            }
            for (name, _) in rows {
                if out.last().is_some_and(|l| name <= *l) {
                    return Err(Error::Protocol("collection names out of order".into()));
                }
                out.push(name);
            }
            match next {
                None => return Ok(out),
                Some(n) if Some(&n) == out.last() => {}
                Some(_) => {
                    return Err(Error::Protocol(
                        "a collections page's cursor doesn't follow its rows".into(),
                    ))
                }
            }
        }
    }

    /// Adds an index on a field path (`age`, `address.city`) and returns at
    /// once; existing documents are indexed in the background. Fails with
    /// [`ErrorCode::CONFLICT`] if the index exists.
    pub fn create_index(&mut self, coll: &str, path: &str) -> Result<()> {
        check_doc(coll, None, None)?;
        self.need_v2()?;
        let req = Request::CreateIndex {
            coll: coll.into(),
            path: path.into(),
        };
        self.call(&req, kind::OK).map(|_| ())
    }

    /// Drops an index; [`ErrorCode::NOT_FOUND`] if there is none.
    pub fn drop_index(&mut self, coll: &str, path: &str) -> Result<()> {
        check_doc(coll, None, None)?;
        self.need_v2()?;
        let req = Request::DropIndex {
            coll: coll.into(),
            path: path.into(),
        };
        self.call(&req, kind::OK).map(|_| ())
    }

    /// A collection's indexes as (path, state JSON such as
    /// `{"state":"ready"}`; a failed one has a `reason`).
    pub fn indexes(&mut self, coll: &str) -> Result<Vec<(String, String)>> {
        check_doc(coll, None, None)?;
        self.need_v2()?;
        let req = Request::Indexes { coll: coll.into() };
        match self.call(&req, kind::ROWS)? {
            Response::Rows { rows, .. } => Ok(rows),
            r => Err(unexpected(&r)),
        }
    }

    /// One page of a find: at most `limit` (id, JSON) rows whose value at
    /// `path` meets `cond`, via a ready index. Pass [`Page::next`] as the
    /// next `after`. [`ErrorCode::INDEX_BUILDING`] while the index fills.
    pub fn find_page(
        &mut self,
        coll: &str,
        path: &str,
        cond: &FindCond,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Page> {
        check_doc(coll, None, None)?;
        if limit == 0 {
            return Err(Error::InvalidInput("find limit must be at least 1".into()));
        }
        self.need_v2()?;
        let req = Request::Find {
            coll: coll.into(),
            path: path.into(),
            cond: cond.clone(),
            after: after.map(str::to_string),
            limit,
        };
        match self.call(&req, kind::ROWS)? {
            Response::Rows { rows, next } => Ok(Page { rows, next }),
            r => Err(unexpected(&r)),
        }
    }

    /// Every document whose value at `path` meets `cond`, as (id, JSON),
    /// a page at a time. Values are JSON text: `FindCond::Eq("36".into())`,
    /// or a range with `("\"a\"".into(), true)` bounds.
    pub fn find(&mut self, coll: &str, path: &str, cond: FindCond) -> Find<'_> {
        Find {
            client: self,
            coll: coll.to_string(),
            path: path.to_string(),
            cond,
            after: None,
            rows: VecDeque::new(),
            done: false,
            empty_pages: 0,
        }
    }

    // ---- graphs (#147, protocol version 3) ----

    /// Adds a node, or replaces the properties (a JSON object) of one that
    /// exists.
    pub fn add_node(&mut self, graph: &str, id: &str, props: &str) -> Result<()> {
        check_graph(graph, &[id], None)?;
        check_json(props)?;
        self.need_v3()?;
        let req = Request::GraphAddNode {
            graph: graph.into(),
            id: id.into(),
            props: props.into(),
        };
        self.call(&req, kind::OK).map(|_| ())
    }

    /// A node's properties as JSON, or `None` if it doesn't exist.
    pub fn node(&mut self, graph: &str, id: &str) -> Result<Option<String>> {
        check_graph(graph, &[id], None)?;
        self.need_v3()?;
        let req = Request::GraphNode {
            graph: graph.into(),
            id: id.into(),
        };
        match self.call(&req, kind::VALUE)? {
            Response::Value(v) => Ok(v),
            r => Err(unexpected(&r)),
        }
    }

    /// Removes a node and every edge naming it, atomically; `false` if it
    /// didn't exist. After a retry, `false` can also mean the first attempt
    /// removed it. [`ErrorCode::TOO_LARGE`] for a node with more edges than
    /// one atomic write holds.
    pub fn remove_node(&mut self, graph: &str, id: &str) -> Result<bool> {
        check_graph(graph, &[id], None)?;
        self.need_v3()?;
        let req = Request::GraphRemoveNode {
            graph: graph.into(),
            id: id.into(),
        };
        found(self.call(&req, kind::OK))
    }

    /// Adds an edge, or replaces its properties. Both nodes must exist:
    /// [`ErrorCode::NOT_FOUND`] names the missing one.
    pub fn add_edge(
        &mut self,
        graph: &str,
        src: &str,
        label: &str,
        dst: &str,
        props: &str,
    ) -> Result<()> {
        check_graph(graph, &[src, dst], Some(label))?;
        check_json(props)?;
        self.need_v3()?;
        let req = Request::GraphAddEdge {
            graph: graph.into(),
            src: src.into(),
            label: label.into(),
            dst: dst.into(),
            props: props.into(),
        };
        self.call(&req, kind::OK).map(|_| ())
    }

    /// An edge's properties as JSON, or `None` if there's no such edge.
    pub fn edge(
        &mut self,
        graph: &str,
        src: &str,
        label: &str,
        dst: &str,
    ) -> Result<Option<String>> {
        check_graph(graph, &[src, dst], Some(label))?;
        self.need_v3()?;
        let req = Request::GraphEdge {
            graph: graph.into(),
            src: src.into(),
            label: label.into(),
            dst: dst.into(),
        };
        match self.call(&req, kind::VALUE)? {
            Response::Value(v) => Ok(v),
            r => Err(unexpected(&r)),
        }
    }

    /// Removes an edge; `false` if there was none (or, after a retry, the
    /// first attempt removed it).
    pub fn remove_edge(&mut self, graph: &str, src: &str, label: &str, dst: &str) -> Result<bool> {
        check_graph(graph, &[src, dst], Some(label))?;
        self.need_v3()?;
        let req = Request::GraphRemoveEdge {
            graph: graph.into(),
            src: src.into(),
            label: label.into(),
            dst: dst.into(),
        };
        found(self.call(&req, kind::OK))
    }

    /// One page of a node's edges in `dir`, only labelled `label` if given:
    /// rows of (`<label>\0<id>`, properties JSON, or "" for
    /// [`Dir::In`](crate::graph::Dir::In)). Pass [`Page::next`] as the next
    /// `after`.
    pub fn neighbours_page(
        &mut self,
        graph: &str,
        id: &str,
        dir: crate::graph::Dir,
        label: Option<&str>,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Page> {
        check_graph(graph, &[id], label)?;
        if limit == 0 {
            return Err(Error::InvalidInput(
                "neighbours limit must be at least 1".into(),
            ));
        }
        self.need_v3()?;
        let req = Request::GraphNeighbours {
            graph: graph.into(),
            id: id.into(),
            out: dir == crate::graph::Dir::Out,
            label: label.map(str::to_string),
            after: after.map(str::to_string),
            limit,
        };
        match self.call(&req, kind::ROWS)? {
            Response::Rows { rows, next } => Ok(Page { rows, next }),
            r => Err(unexpected(&r)),
        }
    }

    /// A node's edges in (label, id) order, a page at a time.
    pub fn neighbours(
        &mut self,
        graph: &str,
        id: &str,
        dir: crate::graph::Dir,
        label: Option<&str>,
    ) -> Neighbours<'_> {
        Neighbours {
            client: self,
            graph: graph.to_string(),
            id: id.to_string(),
            dir,
            label: label.map(str::to_string),
            after: None,
            rows: VecDeque::new(),
            done: false,
        }
    }

    /// One page of a graph's nodes after the id `after`, as (id, properties
    /// JSON) rows. Pass [`Page::next`] as the next `after`.
    pub fn nodes_page(&mut self, graph: &str, after: Option<&str>, limit: u32) -> Result<Page> {
        check_graph(graph, after.as_slice(), None)?;
        if limit == 0 {
            return Err(Error::InvalidInput("nodes limit must be at least 1".into()));
        }
        self.need_v3()?;
        let req = Request::GraphNodes {
            graph: graph.into(),
            after: after.map(str::to_string),
            limit,
        };
        match self.call(&req, kind::ROWS)? {
            Response::Rows { rows, next } => Ok(Page { rows, next }),
            r => Err(unexpected(&r)),
        }
    }

    /// One page of graph names after `after`, at most `limit` (capped at
    /// 1000), as (name, "") rows. Pass [`Page::next`] as the next `after`.
    pub fn graphs_page(&mut self, after: Option<&str>, limit: u32) -> Result<Page> {
        if let Some(a) = after {
            check_graph(a, &[], None)?;
        }
        if limit == 0 {
            return Err(Error::InvalidInput(
                "graphs limit must be at least 1".into(),
            ));
        }
        self.need_v3()?;
        let req = Request::Graphs {
            after: after.map(str::to_string),
            limit,
        };
        match self.call(&req, kind::ROWS)? {
            Response::Rows { rows, next } => Ok(Page { rows, next }),
            r => Err(unexpected(&r)),
        }
    }

    /// Every graph's name, in order. It collects them all: for a server
    /// with very many graphs, page with [`Client::graphs_page`].
    pub fn graphs(&mut self) -> Result<Vec<String>> {
        self.need_v3()?;
        let mut out: Vec<String> = Vec::new();
        loop {
            let req = Request::Graphs {
                after: out.last().cloned(),
                limit: MAX_SCAN_ROWS,
            };
            let (rows, next) = match self.call(&req, kind::ROWS)? {
                Response::Rows { rows, next } => (rows, next),
                r => return Err(unexpected(&r)),
            };
            if rows.is_empty() && next.is_some() {
                return Err(Error::Protocol("an empty graphs page with a cursor".into()));
            }
            for (name, _) in rows {
                if out.last().is_some_and(|l| name <= *l) {
                    return Err(Error::Protocol("graph names out of order".into()));
                }
                out.push(name);
            }
            match next {
                None => return Ok(out),
                Some(n) if Some(&n) == out.last() => {}
                Some(_) => {
                    return Err(Error::Protocol(
                        "a graphs page's cursor doesn't follow its rows".into(),
                    ))
                }
            }
        }
    }

    /// Runs a multi-hop traversal from `t.start` over `graph` (#99) and
    /// returns the server's answer. The server clamps each limit to its own
    /// cap (100,000 visits, 1,000 results, 3 s, 4 MiB of path bytes) and
    /// says which it used; a
    /// zero limit asks for the cap. A traversal only reads, so a retry is
    /// safe.
    pub fn traverse(
        &mut self,
        graph: &str,
        t: &crate::graph::traverse::Traversal,
    ) -> Result<wire::TraverseReply> {
        check_graph(graph, &[&t.start], None)?;
        if t.hops.is_empty() || t.hops.len() > crate::graph::traverse::MAX_HOPS {
            return Err(Error::InvalidInput(format!(
                "a traversal takes 1 to {} hops",
                crate::graph::traverse::MAX_HOPS
            )));
        }
        for h in &t.hops {
            if let Some(l) = &h.label {
                check_graph(graph, &[], Some(l))?;
            }
        }
        let filter = match &t.filter {
            None => None,
            Some(f) => {
                let equals = f.equals.to_json();
                if f.field.is_empty() || f.field.len() > 1024 {
                    return Err(Error::InvalidInput(
                        "the filter field must be 1 to 1024 bytes".into(),
                    ));
                }
                if equals.len() > wire::MAX_FILTER_VALUE {
                    return Err(Error::InvalidInput("the filter value is too large".into()));
                }
                Some((f.field.clone(), equals))
            }
        };
        self.need_v3()?;
        let sat = |n: usize| n.min(u32::MAX as usize) as u32;
        let req = Request::GraphTraverse {
            graph: graph.into(),
            start: t.start.clone(),
            hops: t.hops.clone(),
            mode: t.mode,
            filter,
            max_visits: sat(t.limits.max_visits),
            max_results: sat(t.limits.max_results),
            timeout_ms: t.limits.timeout.as_millis().min(u32::MAX as u128) as u32,
            max_result_bytes: sat(t.limits.max_result_bytes),
        };
        match self.call(&req, kind::TRAVERSAL)? {
            Response::Traversal(r) => Ok(r),
            r => Err(unexpected(&r)),
        }
    }

    /// Sends one request as it is and returns the server's success answer;
    /// an error answer comes back as [`Error::Server`]. For callers that
    /// build requests themselves (the MCP server, #129). Retried like the
    /// typed calls, except DOC_INSERT and SQL, which are sent once. Hello and Auth
    /// are refused: the client logs in by itself.
    pub fn send(&mut self, req: &Request) -> Result<Response> {
        let want = match req {
            Request::Hello { .. } | Request::Auth { .. } => {
                return Err(Error::InvalidInput(
                    "Hello and Auth are the client's own; it logs in by itself".into(),
                ))
            }
            Request::Ping => kind::PONG,
            Request::Get { .. }
            | Request::DocGet { .. }
            | Request::DocPatch { .. }
            | Request::GraphNode { .. }
            | Request::GraphEdge { .. }
            | Request::Sql { .. } => kind::VALUE,
            Request::Put { .. }
            | Request::Delete { .. }
            | Request::WriteBatch { .. }
            | Request::DocInsert { .. }
            | Request::DocReplace { .. }
            | Request::DocUpsert { .. }
            | Request::DocDelete { .. }
            | Request::CreateIndex { .. }
            | Request::DropIndex { .. }
            | Request::GraphAddNode { .. }
            | Request::GraphRemoveNode { .. }
            | Request::GraphAddEdge { .. }
            | Request::GraphRemoveEdge { .. } => kind::OK,
            Request::Scan { .. }
            | Request::DocScan { .. }
            | Request::Collections { .. }
            | Request::Indexes { .. }
            | Request::Find { .. }
            | Request::GraphNeighbours { .. }
            | Request::Graphs { .. }
            | Request::GraphNodes { .. } => kind::ROWS,
            Request::GraphTraverse { .. } => kind::TRAVERSAL,
        };
        let since = req.since();
        if since > 1 {
            self.with_retry(|c| c.ensure_connected())?;
            if self.version < since {
                return Err(Error::Protocol(format!(
                    "the server speaks protocol version {}; this request needs version {since}",
                    self.version
                )));
            }
        }
        if matches!(req, Request::DocInsert { .. } | Request::Sql { .. }) {
            self.call_once(req, want)
        } else {
            self.call(req, want)
        }
    }

    // graphs need protocol version 3
    fn need_v3(&mut self) -> Result<()> {
        self.with_retry(|c| c.ensure_connected())?;
        if self.version < 3 {
            return Err(Error::Protocol(format!(
                "the server speaks protocol version {}; graphs need version 3",
                self.version
            )));
        }
        Ok(())
    }

    // documents need protocol version 2: say so, rather than send a
    // request a version 1 server calls unknown
    fn need_v2(&mut self) -> Result<()> {
        self.with_retry(|c| c.ensure_connected())?;
        if self.version < 2 {
            return Err(Error::Protocol(format!(
                "the server speaks protocol version {}; documents need version 2",
                self.version
            )));
        }
        Ok(())
    }

    /// Whether this client holds an open connection with no answer pending.
    pub fn is_connected(&self) -> bool {
        self.stream.is_some() && !self.in_flight
    }

    pub fn ping(&mut self) -> Result<()> {
        self.call(&Request::Ping, kind::PONG).map(|_| ())
    }

    /// The live value of `key`, or `None`.
    pub fn get(&mut self, key: &str) -> Result<Option<String>> {
        check_key(key)?;
        match self.call(
            &Request::Get {
                key: key.to_string(),
            },
            kind::VALUE,
        )? {
            Response::Value(v) => Ok(v),
            r => Err(unexpected(&r)),
        }
    }

    /// Answers once the write is durable on the server.
    pub fn put(&mut self, key: &str, value: &str) -> Result<()> {
        check_key(key)?;
        check_value(value)?;
        let req = Request::Put {
            key: key.to_string(),
            value: value.to_string(),
        };
        self.call(&req, kind::OK).map(|_| ())
    }

    /// Answers once the delete is durable. Deleting a missing key is fine.
    pub fn delete(&mut self, key: &str) -> Result<()> {
        check_key(key)?;
        let req = Request::Delete {
            key: key.to_string(),
        };
        self.call(&req, kind::OK).map(|_| ())
    }

    /// Every live row in `range`, in key order, a page at a time.
    /// `range` is `a..b`, `a..`, `..b` or `..`: the server scans
    /// `[start, end)`, so `..=` doesn't compile:
    ///
    /// ```compile_fail
    /// # fn f(c: &mut youdaheDB::client::Client) {
    /// c.scan("a"..="m");
    /// # }
    /// ```
    ///
    /// Pages are not a snapshot: a write between two pages may or may not
    /// show up. After an error the iterator ends.
    pub fn scan<R: ScanRange>(&mut self, range: R) -> Scan<'_> {
        let (start, end) = range.bounds();
        Scan {
            client: self,
            next: start,
            end,
            rows: VecDeque::new(),
            done: false,
            page_size: MAX_SCAN_ROWS,
        }
    }

    /// One page of at most `limit` rows (the server caps it at 1000) from
    /// `[start, end)`. Pass [`Page::next`] as the next `start`.
    pub fn scan_page(
        &mut self,
        start: Option<&str>,
        end: Option<&str>,
        limit: u32,
    ) -> Result<Page> {
        if limit == 0 {
            return Err(Error::InvalidInput("scan limit must be at least 1".into()));
        }
        // not check_key: the server's cursor is a key plus one byte, and a
        // bound needn't be a key at all; just keep the frame well under
        // the server's limit
        let bounds = start.map_or(0, str::len) + end.map_or(0, str::len);
        if bounds > MAX_VALUE_LEN {
            return Err(Error::InvalidInput(format!(
                "scan bounds are {bounds} bytes; the limit is {MAX_VALUE_LEN}"
            )));
        }
        let req = Request::Scan {
            start: start.map(str::to_string),
            end: end.map(str::to_string),
            limit,
        };
        match self.call(&req, kind::ROWS)? {
            Response::Rows { rows, next } => Ok(Page { rows, next }),
            r => Err(unexpected(&r)),
        }
    }

    fn call(&mut self, req: &Request, want: u8) -> Result<Response> {
        self.with_retry(|c| c.call_once(req, want))
    }

    fn with_retry<T>(&mut self, mut f: impl FnMut(&mut Client) -> Result<T>) -> Result<T> {
        let retry = self.opts.retry;
        let mut tries = 0;
        loop {
            tries += 1;
            match f(self) {
                Err(e) if e.is_transient() && tries < retry.attempts.max(1) => {
                    self.disconnect();
                    let wait = retry.wait(&self.opts.env, tries - 1);
                    self.opts.env.sleep(wait);
                }
                other => return other,
            }
        }
    }

    fn disconnect(&mut self) {
        if let Some(s) = self.stream.take() {
            let _ = s.shutdown();
        }
        self.in_flight = false;
    }

    fn call_once(&mut self, req: &Request, want: u8) -> Result<Response> {
        self.ensure_connected()?;
        let id = self.take_id();
        let deadline = later(self.opts.env.now(), self.opts.io_timeout);
        self.in_flight = true;
        let result = self.exchange(req, id, want, deadline);
        match &result {
            Ok(_) => self.in_flight = false,
            // only these leave the connection open (docs/protocol.md)
            Err(Error::Server { code, .. })
                if matches!(
                    *code,
                    ErrorCode::BAD_REQUEST
                        | ErrorCode::ENGINE
                        | ErrorCode::CONFLICT
                        | ErrorCode::NOT_FOUND
                        | ErrorCode::INVALID_DOCUMENT
                        | ErrorCode::INDEX_BUILDING
                        | ErrorCode::READ_ONLY
                ) =>
            {
                self.in_flight = false
            }
            Err(_) => self.disconnect(),
        }
        result
    }

    fn exchange(
        &mut self,
        req: &Request,
        id: u32,
        want: u8,
        deadline: Duration,
    ) -> Result<Response> {
        let env = self.opts.env.clone();
        let stream = self.stream.as_mut().expect("connected");
        let mut t = Timed {
            s: stream.as_mut(),
            env: &env,
            deadline,
        };
        t.write_all(&req.encode(id))?;
        let (got, resp) = read_response(&mut t)?;
        if got == 0 {
            // about the whole connection, whatever the code: done with it
            self.disconnect();
        }
        match resp {
            // id 0: the server refused the connection itself
            Response::Error { code, message } if got == id || got == 0 => {
                Err(Error::Server { code, message })
            }
            _ if got != id => Err(Error::Protocol(format!(
                "answer to request {got}, expected {id}"
            ))),
            r if kind_of(&r) == want => Ok(r),
            r => Err(unexpected(&r)),
        }
    }

    fn take_id(&mut self) -> u32 {
        let id = self.next_id;
        // 0 is the server's "whole connection" id: never use it
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        id
    }

    fn ensure_connected(&mut self) -> Result<()> {
        if self.stream.is_some() {
            return Ok(());
        }
        let mut last = None;
        for addr in self.addrs.clone() {
            match self.opts.env.connect(addr, self.opts.connect_timeout) {
                Ok(s) => {
                    self.stream = Some(s);
                    self.next_id = 1;
                    let deadline = later(self.opts.env.now(), self.opts.io_timeout);
                    match self.handshake(deadline) {
                        Ok(()) => return Ok(()),
                        Err(e) => {
                            self.disconnect();
                            // another address may be a live server; an
                            // answer from this one (an error, a bad login)
                            // stands
                            if !matches!(e, Error::Network(_)) {
                                return Err(e);
                            }
                            last = Some(e);
                        }
                    }
                }
                Err(e) => last = Some(Error::Network(e)),
            }
        }
        Err(last.unwrap_or_else(|| {
            Error::Network(io::Error::new(
                io::ErrorKind::NotFound,
                "no address to connect to",
            ))
        }))
    }

    fn handshake(&mut self, deadline: Duration) -> Result<()> {
        let env = self.opts.env.clone();
        let login = self.opts.login.clone();
        let (min_iterations, max_iterations) = (self.opts.min_iterations, self.opts.max_iterations);
        let hello_id = self.take_id();
        let hello = Request::Hello {
            min_version: MIN_VERSION,
            max_version: VERSION,
            capabilities: 0,
            mechanism: if login.is_some() { MECHANISM } else { "NONE" }.to_string(),
        };
        let mut session = None;
        let mut out = hello.encode(hello_id);
        let mut auth_id = 0;
        if let Some(l) = &login {
            let mut nonce = [0u8; 24];
            env.fill_secure_random(&mut nonce)?;
            let s = ClientSession::new(&l.user, &l.password, &base64_encode(&nonce))
                .map_err(|e| Error::InvalidInput(e.0.to_string()))?;
            auth_id = self.take_id();
            // pipelined with the Hello: one round trip fewer
            out.extend(Request::Auth { data: s.first() }.encode(auth_id));
            session = Some(s);
        }
        let final_id = self.take_id();
        let stream = self.stream.as_mut().expect("connected");
        let mut t = Timed {
            s: stream.as_mut(),
            env: &env,
            deadline,
        };
        t.write_all(&out)?;
        let ids = [hello_id, auth_id];
        if let (Some(mut s), Some(l)) = (session, login) {
            let server_first = expect_auth_reply(&mut t, auth_id, &ids)?;
            let client_final = s.respond_with(&server_first, |salt, iterations| {
                if iterations > max_iterations {
                    return Err(AuthError("server asks for more iterations than allowed"));
                }
                if iterations < min_iterations {
                    return Err(AuthError("server asks for fewer iterations than allowed"));
                }
                Ok(salted(&l, salt, iterations))
            })?;
            t.write_all(&Request::Auth { data: client_final }.encode(final_id))?;
            let server_final = expect_auth_reply(&mut t, final_id, &[hello_id, final_id])?;
            s.verify(&server_final)?;
        }
        match read_response(&mut t)? {
            (id, Response::Welcome { version, .. }) if id == hello_id => {
                if !(MIN_VERSION..=VERSION).contains(&version) {
                    return Err(Error::Protocol(format!(
                        "server picked version {version}; we offered {MIN_VERSION} to {VERSION}"
                    )));
                }
                self.version = version;
                Ok(())
            }
            (id, Response::Error { code, message }) if id == hello_id || id == 0 => {
                Err(Error::Server { code, message })
            }
            (id, r) => Err(Error::Protocol(format!(
                "expected WELCOME for {hello_id}, got {} for {id}",
                name(&r)
            ))),
        }
    }
}

fn salted(l: &Login, salt: &[u8], iterations: u32) -> [u8; DIGEST_LEN] {
    // held while PBKDF2 runs: connections logging in together compute it once
    let mut cache = lock(&l.salted);
    if let Some(c) = cache.as_ref() {
        if c.salt == salt && c.iterations == iterations {
            return c.key;
        }
    }
    let key = pbkdf2_hmac_sha256(l.password.as_bytes(), salt, iterations);
    *cache = Some(Salted {
        salt: salt.to_vec(),
        iterations,
        key,
    });
    key
}

// during a login: the AUTH_REPLY for `want`, or an error for any of `ids`
fn expect_auth_reply(t: &mut Timed<'_>, want: u32, ids: &[u32]) -> Result<String> {
    match read_response(t)? {
        (id, Response::AuthReply { data }) if id == want => Ok(data),
        (id, Response::Error { code, message }) if id == 0 || ids.contains(&id) => {
            Err(Error::Server { code, message })
        }
        (_, Response::Welcome { .. }) => Err(Error::Protocol(
            "server skipped authentication: WELCOME before it proved it knows the password".into(),
        )),
        (id, r) => Err(Error::Protocol(format!(
            "expected AUTH_REPLY for {want}, got {} for {id}",
            name(&r)
        ))),
    }
}

fn read_response(t: &mut Timed<'_>) -> Result<(u32, Response)> {
    let f = wire::read_frame(t, MAX_RESPONSE_FRAME)?;
    if f.flags != 0 {
        return Err(Error::Protocol(format!(
            "response flags {:#x} set",
            f.flags
        )));
    }
    let r = Response::decode(f.kind, &f.body)
        .map_err(|e| Error::Protocol(format!("bad response: {}", e.message)))?;
    Ok((f.id, r))
}

// a deadline `d` from `now`; a huge timeout means no deadline, not a panic
pub(crate) fn later(now: Duration, d: Duration) -> Duration {
    now.checked_add(d).unwrap_or(Duration::MAX)
}

fn resolve(addr: impl ToSocketAddrs) -> Result<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> = addr
        .to_socket_addrs()
        .map_err(|e| match e.kind() {
            // not an address at all: retrying won't fix a typo
            io::ErrorKind::InvalidInput => Error::InvalidInput(format!("bad address: {e}")),
            _ => Error::Network(e),
        })?
        .collect();
    if addrs.is_empty() {
        return Err(Error::InvalidInput("address resolved to nothing".into()));
    }
    Ok(addrs)
}

// the server's rules, checked before anything is sent
fn check_graph(graph: &str, ids: &[&str], label: Option<&str>) -> Result<()> {
    let bad = |e: crate::graph::GraphError| Error::InvalidInput(e.to_string());
    crate::graph::check_graph(graph).map_err(bad)?;
    for id in ids {
        crate::graph::check_id(id).map_err(bad)?;
    }
    if let Some(l) = label {
        crate::graph::check_label(l).map_err(bad)?;
    }
    Ok(())
}

fn check_json(text: &str) -> Result<()> {
    if text.len() > MAX_VALUE_LEN {
        return Err(Error::InvalidInput(format!(
            "properties are {} bytes; the limit is {MAX_VALUE_LEN}",
            text.len()
        )));
    }
    Ok(())
}

// an OK answer, or NOT_FOUND as false
fn found(r: Result<Response>) -> Result<bool> {
    match r {
        Ok(_) => Ok(true),
        Err(Error::Server { code, .. }) if code == ErrorCode::NOT_FOUND => Ok(false),
        Err(e) => Err(e),
    }
}

fn check_doc(coll: &str, id: Option<&str>, json: Option<&str>) -> Result<()> {
    crate::docs::check_collection(coll).map_err(|e| Error::InvalidInput(e.to_string()))?;
    if let Some(id) = id {
        crate::docs::check_id(id).map_err(|e| Error::InvalidInput(e.to_string()))?;
    }
    if let Some(j) = json {
        if j.len() > MAX_VALUE_LEN {
            return Err(Error::InvalidInput(format!(
                "the document is {} bytes; the limit is {MAX_VALUE_LEN}",
                j.len()
            )));
        }
    }
    Ok(())
}

fn check_key(key: &str) -> Result<()> {
    if key.len() > MAX_KEY_LEN {
        return Err(Error::InvalidInput(format!(
            "key is {} bytes; the limit is {MAX_KEY_LEN}",
            key.len()
        )));
    }
    Ok(())
}

fn check_value(value: &str) -> Result<()> {
    if value.len() > MAX_VALUE_LEN {
        return Err(Error::InvalidInput(format!(
            "value is {} bytes; the limit is {MAX_VALUE_LEN}",
            value.len()
        )));
    }
    Ok(())
}

fn kind_of(r: &Response) -> u8 {
    match r {
        Response::Welcome { .. } => kind::WELCOME,
        Response::Pong => kind::PONG,
        Response::Value(_) => kind::VALUE,
        Response::Ok => kind::OK,
        Response::Rows { .. } => kind::ROWS,
        Response::AuthReply { .. } => kind::AUTH_REPLY,
        Response::Traversal(_) => kind::TRAVERSAL,
        Response::Error { .. } => kind::ERROR,
    }
}

fn name(r: &Response) -> &'static str {
    match r {
        Response::Welcome { .. } => "WELCOME",
        Response::Pong => "PONG",
        Response::Value(_) => "VALUE",
        Response::Ok => "OK",
        Response::Rows { .. } => "ROWS",
        Response::AuthReply { .. } => "AUTH_REPLY",
        Response::Traversal(_) => "TRAVERSAL",
        Response::Error { .. } => "ERROR",
    }
}

fn unexpected(r: &Response) -> Error {
    Error::Protocol(format!("unexpected {} answer", name(r)))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A stream whose every read and write gets only what's left of one
/// absolute deadline: a server that trickles bytes can't stretch a request.
struct Timed<'a> {
    s: &'a mut dyn EnvStream,
    env: &'a EnvRef,
    deadline: Duration,
}

impl Timed<'_> {
    fn left(&self) -> io::Result<Duration> {
        let left = self.deadline.saturating_sub(self.env.now());
        if left.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the server didn't answer in time",
            ));
        }
        Ok(left)
    }
}

impl Read for Timed<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.left()?;
        self.s.set_read_timeout(Some(left))?;
        self.s.read(buf)
    }
}

impl Write for Timed<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let left = self.left()?;
        self.s.set_write_timeout(Some(left))?;
        self.s.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.s.flush()
    }
}

/// One page of a scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub rows: Vec<(String, String)>,
    /// Where the next page starts, if there may be more.
    pub next: Option<String>,
}

/// The key ranges a scan accepts: `a..b`, `a..`, `..b` and `..`.
pub trait ScanRange: sealed::Sealed {
    #[doc(hidden)]
    fn bounds(self) -> (Option<String>, Option<String>);
}

mod sealed {
    pub trait Sealed {}
}

impl sealed::Sealed for Range<&str> {}
impl ScanRange for Range<&str> {
    fn bounds(self) -> (Option<String>, Option<String>) {
        (Some(self.start.into()), Some(self.end.into()))
    }
}
impl sealed::Sealed for RangeFrom<&str> {}
impl ScanRange for RangeFrom<&str> {
    fn bounds(self) -> (Option<String>, Option<String>) {
        (Some(self.start.into()), None)
    }
}
impl sealed::Sealed for RangeTo<&str> {}
impl ScanRange for RangeTo<&str> {
    fn bounds(self) -> (Option<String>, Option<String>) {
        (None, Some(self.end.into()))
    }
}
impl sealed::Sealed for RangeFull {}
impl ScanRange for RangeFull {
    fn bounds(self) -> (Option<String>, Option<String>) {
        (None, None)
    }
}

// A page must move forward: rows in order from `start`, and a cursor past
// the last of them. Otherwise a broken or hostile server could keep the
// iterator going forever, or repeat rows.
fn check_progress(start: Option<&str>, end: Option<&str>, p: &Page) -> Result<()> {
    let mut prev = start;
    for (i, (k, _)) in p.rows.iter().enumerate() {
        let ok = match prev {
            None => true,
            Some(s) if i == 0 => k.as_str() >= s,
            Some(s) => k.as_str() > s,
        };
        if !ok {
            return Err(Error::Protocol("scan rows out of order".into()));
        }
        if end.is_some_and(|e| k.as_str() >= e) {
            return Err(Error::Protocol("scan row past the end of the range".into()));
        }
        prev = Some(k);
    }
    if let Some(n) = &p.next {
        match p.rows.last() {
            Some((last, _)) if n > last => {}
            _ => {
                return Err(Error::Protocol(
                    "scan cursor doesn't move past the page".into(),
                ))
            }
        }
    }
    Ok(())
}

/// Rows of a scan, fetched a page at a time. See [`Client::scan`].
pub struct Scan<'c> {
    client: &'c mut Client,
    next: Option<String>,
    end: Option<String>,
    rows: VecDeque<(String, String)>,
    done: bool,
    page_size: u32,
}

impl Scan<'_> {
    /// Rows to ask for per round trip (1000, the server's cap). Smaller
    /// when only the first few rows are wanted.
    pub fn page_size(mut self, rows: u32) -> Self {
        self.page_size = rows.clamp(1, MAX_SCAN_ROWS);
        self
    }
}

impl Iterator for Scan<'_> {
    type Item = Result<(String, String)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(row) = self.rows.pop_front() {
                return Some(Ok(row));
            }
            if self.done {
                return None;
            }
            let page =
                self.client
                    .scan_page(self.next.as_deref(), self.end.as_deref(), self.page_size);
            match page {
                Ok(p) => {
                    if let Err(e) = check_progress(self.next.as_deref(), self.end.as_deref(), &p) {
                        self.done = true;
                        return Some(Err(e));
                    }
                    self.rows.extend(p.rows);
                    self.done = p.next.is_none();
                    self.next = p.next;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

/// Documents of a collection as (id, JSON), fetched a page at a time. See
/// [`Client::docs`]. After an error the iterator ends.
pub struct Docs<'c> {
    client: &'c mut Client,
    coll: String,
    after: Option<String>,
    rows: VecDeque<(String, String)>,
    done: bool,
}

impl Iterator for Docs<'_> {
    type Item = Result<(String, String)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(row) = self.rows.pop_front() {
                return Some(Ok(row));
            }
            if self.done {
                return None;
            }
            match self
                .client
                .doc_page(&self.coll, self.after.as_deref(), MAX_SCAN_ROWS)
            {
                Ok(p) => {
                    // ids must climb past the cursor, or a bad server could
                    // loop us forever
                    let mut last = self.after.clone();
                    for (id, _) in &p.rows {
                        if last.as_deref().is_some_and(|l| id.as_str() <= l) {
                            self.done = true;
                            return Some(Err(Error::Protocol("document ids out of order".into())));
                        }
                        last = Some(id.clone());
                    }
                    if p.next.is_some() && (p.rows.is_empty() || p.next != last) {
                        self.done = true;
                        return Some(Err(Error::Protocol(
                            "a document page's cursor doesn't follow its rows".into(),
                        )));
                    }
                    self.rows.extend(p.rows);
                    self.done = p.next.is_none();
                    self.after = p.next;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

/// One edge from a node, as [`Client::neighbours`] yields it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NeighbourRow {
    pub label: String,
    /// The node at the other end.
    pub id: String,
    /// The edge's properties as JSON for an outgoing edge; `None` for an
    /// incoming one (ask [`Client::edge`]).
    pub props: Option<String>,
}

/// A node's edges, fetched a page at a time. See [`Client::neighbours`].
/// After an error the iterator ends.
pub struct Neighbours<'c> {
    client: &'c mut Client,
    graph: String,
    id: String,
    dir: crate::graph::Dir,
    label: Option<String>,
    after: Option<String>,
    rows: VecDeque<NeighbourRow>,
    done: bool,
}

impl Iterator for Neighbours<'_> {
    type Item = Result<NeighbourRow>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(row) = self.rows.pop_front() {
                return Some(Ok(row));
            }
            if self.done {
                return None;
            }
            let page = self.client.neighbours_page(
                &self.graph,
                &self.id,
                self.dir,
                self.label.as_deref(),
                self.after.as_deref(),
                MAX_SCAN_ROWS,
            );
            let fail = |s: &mut Self, m: &str| {
                s.done = true;
                Some(Err(Error::Protocol(m.into())))
            };
            match page {
                Ok(p) => {
                    // keys must climb past the cursor, or a bad server could
                    // loop us forever
                    let mut last = self.after.clone();
                    for (key, props) in p.rows {
                        if last.as_deref().is_some_and(|l| key.as_str() <= l) {
                            return fail(self, "neighbours out of order");
                        }
                        let Some((label, id)) = key.split_once('\0') else {
                            return fail(self, "a neighbours row without a NUL");
                        };
                        if self.label.as_deref().is_some_and(|f| f != label) {
                            return fail(self, "a neighbours row outside the label filter");
                        }
                        self.rows.push_back(NeighbourRow {
                            label: label.to_string(),
                            id: id.to_string(),
                            props: (self.dir == crate::graph::Dir::Out).then_some(props),
                        });
                        last = Some(key);
                    }
                    if p.next.is_some() && (self.rows.is_empty() || p.next != last) {
                        return fail(self, "a neighbours page's cursor doesn't follow its rows");
                    }
                    self.done = p.next.is_none();
                    self.after = p.next;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

/// Documents found through an index, fetched a page at a time. See
/// [`Client::find`]. After an error the iterator ends.
pub struct Find<'c> {
    client: &'c mut Client,
    coll: String,
    path: String,
    cond: FindCond,
    after: Option<String>,
    rows: VecDeque<(String, String)>,
    done: bool,
    // a page may be empty with a cursor (its entries all went stale), but
    // not forever
    empty_pages: u32,
}

impl Iterator for Find<'_> {
    type Item = Result<(String, String)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(row) = self.rows.pop_front() {
                return Some(Ok(row));
            }
            if self.done {
                return None;
            }
            let page = self.client.find_page(
                &self.coll,
                &self.path,
                &self.cond,
                self.after.as_deref(),
                MAX_SCAN_ROWS,
            );
            match page {
                Ok(p) => {
                    // the cursor must move forward, or a bad server could
                    // loop us forever
                    let stuck = match (&p.next, &self.after) {
                        (Some(n), Some(a)) => n <= a,
                        _ => false,
                    };
                    self.empty_pages = if p.rows.is_empty() {
                        self.empty_pages + 1
                    } else {
                        0
                    };
                    if stuck || self.empty_pages > 10_000 {
                        self.done = true;
                        return Some(Err(Error::Protocol(
                            "a find page's cursor doesn't move forward".into(),
                        )));
                    }
                    self.rows.extend(p.rows);
                    self.done = p.next.is_none();
                    self.after = p.next;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}
