//! QA's adversarial tests for cancelling a SELECT by closing its connection
//! (#135), over real loopback sockets. The server's streams are wrapped so a
//! test can hold a SELECT between two pages: nothing here depends on how
//! long a scan takes.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use youdaheDB::client::{Client, Options};
use youdaheDB::env::{
    std_env, Env, EnvFile, EnvListener, EnvLock, EnvRef, EnvStream, EnvThread, MemEnv, ThreadBody,
};
use youdaheDB::json;
use youdaheDB::log::Logger;
use youdaheDB::scram::MIN_ITERATIONS;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::users::UsersFile;
use youdaheDB::wire::{self, ErrorCode, Request, Response, MAX_RESPONSE_FRAME};
use youdaheDB::Engine;

/// Rows in `t`. A whole scan asks before pages of 256, 256, 256 and 232 rows
/// and before the empty one that ends it.
const ROWS: usize = 1000;
const WHOLE_SCAN: usize = 5;
const SCAN: &str = "SELECT id FROM t WHERE n = -1";
const PATIENCE: Duration = Duration::from_secs(20);

fn wait_for(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < PATIENCE, "waited too long for {what}");
        thread::sleep(Duration::from_millis(1));
    }
}

/// What the server's connections do, and where to hold them.
#[derive(Default)]
struct Gate {
    /// The ask (counted per connection) that waits here; 0 for none.
    hold_at: AtomicUsize,
    /// Connections that have been held.
    held: AtomicUsize,
    /// Held connections that have seen their reading side end.
    saw_close: AtomicUsize,
    /// Times any connection asked whether its client left.
    asks: AtomicUsize,
    /// Reads begun on any connection.
    reads: AtomicUsize,
}

impl Gate {
    /// Holds each connection at its `ask`th question, and lets go of those
    /// held at another.
    fn hold(&self, ask: usize) {
        self.held.store(0, Ordering::SeqCst);
        self.saw_close.store(0, Ordering::SeqCst);
        self.hold_at.store(ask, Ordering::SeqCst);
    }
    fn release(&self) {
        self.hold_at.store(0, Ordering::SeqCst);
    }
    fn wait_held(&self, n: usize) {
        wait_for("held SELECTs", || self.held.load(Ordering::SeqCst) == n);
    }
    fn wait_saw_close(&self, n: usize) {
        wait_for("closes", || self.saw_close.load(Ordering::SeqCst) == n);
    }
    fn asks(&self) -> usize {
        self.asks.load(Ordering::SeqCst)
    }
}

struct GateStream {
    inner: Box<dyn EnvStream>,
    gate: Arc<Gate>,
    asks: AtomicUsize,
}

impl Read for GateStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.gate.reads.fetch_add(1, Ordering::SeqCst);
        self.inner.read(buf)
    }
}

impl Write for GateStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl EnvStream for GateStream {
    fn set_read_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.inner.set_read_timeout(t)
    }
    fn set_write_timeout(&self, t: Option<Duration>) -> io::Result<()> {
        self.inner.set_write_timeout(t)
    }
    fn shutdown(&self) -> io::Result<()> {
        self.inner.shutdown()
    }
    fn shutdown_read(&self) -> io::Result<()> {
        self.inner.shutdown_read()
    }
    fn peer_closed(&self) -> io::Result<bool> {
        let g = &self.gate;
        g.asks.fetch_add(1, Ordering::SeqCst);
        let ask = self.asks.fetch_add(1, Ordering::SeqCst) + 1;
        if g.hold_at.load(Ordering::SeqCst) == ask {
            g.held.fetch_add(1, Ordering::SeqCst);
            let start = Instant::now();
            let mut seen = false;
            while g.hold_at.load(Ordering::SeqCst) == ask && start.elapsed() < PATIENCE {
                if !seen && self.inner.peer_closed()? {
                    seen = true;
                    g.saw_close.fetch_add(1, Ordering::SeqCst);
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
        self.inner.peer_closed()
    }
    fn try_clone(&self) -> io::Result<Box<dyn EnvStream>> {
        self.inner.try_clone() // only ever used to shut the connection
    }
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.inner.peer_addr()
    }
}

struct GateListener(Box<dyn EnvListener>, Arc<Gate>);

impl EnvListener for GateListener {
    fn accept(&self) -> io::Result<(Box<dyn EnvStream>, SocketAddr)> {
        let (inner, peer) = self.0.accept()?;
        let stream = GateStream {
            inner,
            gate: self.1.clone(),
            asks: AtomicUsize::new(0),
        };
        Ok((Box::new(stream), peer))
    }
    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

struct GateEnv(EnvRef, Arc<Gate>);

impl Env for GateEnv {
    fn open_read(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.open_read(p)
    }
    fn open_rw(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.open_rw(p)
    }
    fn open_append(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.open_append(p)
    }
    fn create_truncate(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.create_truncate(p)
    }
    fn rename(&self, a: &Path, b: &Path) -> io::Result<()> {
        self.0.rename(a, b)
    }
    fn remove_file(&self, p: &Path) -> io::Result<()> {
        self.0.remove_file(p)
    }
    fn read_dir(&self, p: &Path) -> io::Result<Vec<PathBuf>> {
        self.0.read_dir(p)
    }
    fn create_dir_all(&self, p: &Path) -> io::Result<()> {
        self.0.create_dir_all(p)
    }
    fn exists(&self, p: &Path) -> bool {
        self.0.exists(p)
    }
    fn is_plain_file(&self, path: &Path) -> io::Result<bool> {
        self.0.is_plain_file(path)
    }
    fn real_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.0.real_path(path)
    }
    fn sync_dir(&self, p: &Path) -> io::Result<()> {
        self.0.sync_dir(p)
    }
    fn lock_file(&self, p: &Path) -> io::Result<Box<dyn EnvLock>> {
        self.0.lock_file(p)
    }
    fn now(&self) -> Duration {
        self.0.now()
    }
    fn logger(&self) -> &Logger {
        self.0.logger()
    }
    fn next_u64(&self) -> u64 {
        self.0.next_u64()
    }
    fn spawn(&self, name: &str, body: ThreadBody) -> io::Result<Box<dyn EnvThread>> {
        self.0.spawn(name, body)
    }
    fn sleep(&self, d: Duration) {
        self.0.sleep(d)
    }
    fn listen(&self, addr: SocketAddr) -> io::Result<Box<dyn EnvListener>> {
        Ok(Box::new(GateListener(self.0.listen(addr)?, self.1.clone())))
    }
    fn connect(&self, addr: SocketAddr, t: Duration) -> io::Result<Box<dyn EnvStream>> {
        self.0.connect(addr, t)
    }
    fn fill_secure_random(&self, buf: &mut [u8]) -> io::Result<()> {
        self.0.fill_secure_random(buf)
    }
    fn create_private(&self, p: &Path) -> io::Result<Box<dyn EnvFile>> {
        self.0.create_private(p)
    }
    fn is_private(&self, p: &Path) -> io::Result<bool> {
        self.0.is_private(p)
    }
}

fn start(tweak: impl FnOnce(&mut ServerConfig)) -> (Engine, Server, Arc<Gate>) {
    let mem: EnvRef = Arc::new(MemEnv::new(135));
    let engine = Engine::open_with_env(&mem, "/db").unwrap();
    let doc = json::parse(r#"{"n":1}"#, json::Limits::default()).unwrap();
    for i in 0..ROWS {
        engine.doc_insert("t", &format!("{i:04}"), &doc).unwrap();
    }
    let mut cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 0)),
        ..ServerConfig::default()
    };
    tweak(&mut cfg);
    let gate = Arc::new(Gate::default());
    let env: EnvRef = Arc::new(GateEnv(std_env(), gate.clone()));
    let server = Server::start(engine.clone(), &env, cfg).unwrap();
    (engine, server, gate)
}

/// A raw connection, past its handshake.
struct Raw(TcpStream);

fn sql(statement: &str) -> Request {
    Request::Sql {
        statement: statement.into(),
        params: "[]".into(),
    }
}

impl Raw {
    fn open(server: &Server) -> Raw {
        let s = TcpStream::connect(server.local_addr()).unwrap();
        s.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut c = Raw(s);
        let hello = Request::Hello {
            min_version: 3,
            max_version: 3,
            capabilities: 0,
            mechanism: "NONE".into(),
        };
        c.send(&[(0, hello)]);
        let (_, r) = c.recv();
        assert!(matches!(r, Response::Welcome { .. }), "{r:?}");
        c
    }
    /// Sends every request in one write.
    fn send(&mut self, requests: &[(u32, Request)]) {
        let bytes: Vec<u8> = requests.iter().flat_map(|(id, r)| r.encode(*id)).collect();
        self.0.write_all(&bytes).unwrap();
    }
    fn recv(&mut self) -> (u32, Response) {
        let f = wire::read_frame(&mut self.0, MAX_RESPONSE_FRAME).unwrap();
        (f.id, Response::decode(f.kind, &f.body).unwrap())
    }
    /// Every byte until the server closes.
    fn rest(&mut self) -> Vec<u8> {
        let mut rest = Vec::new();
        self.0.read_to_end(&mut rest).unwrap();
        rest
    }
}

#[track_caller]
fn whole_scan((id, r): (u32, Response), want: u32) {
    assert_eq!(id, want);
    match r {
        Response::Value(Some(v)) => assert!(v.contains(r#""scanned":1000"#), "{v}"),
        other => panic!("{other:?}"),
    }
}

#[track_caller]
fn refused(r: Response, want: ErrorCode) {
    assert!(
        matches!(r, Response::Error { code, .. } if code == want),
        "{r:?}"
    );
}

#[test]
fn many_cancels_at_once_give_back_every_slot_and_the_whole_budget() {
    const N: usize = 24;
    let one = 2 * MAX_RESPONSE_FRAME as usize; // what a running SELECT reserves
    let (_e, server, gate) = start(|c| {
        c.max_connections = N + 1;
        c.memory_budget = N * one + (1 << 20);
    });
    for round in 1..=3 {
        gate.hold(2);
        let mut clients: Vec<Raw> = (0..N).map(|_| Raw::open(&server)).collect();
        for c in &mut clients {
            c.send(&[(1, sql(SCAN))]);
        }
        gate.wait_held(N);
        // the SELECTs hold the whole budget, and with this one every slot
        let mut extra = Raw::open(&server);
        extra.send(&[(1, sql(SCAN))]);
        refused(extra.recv().1, ErrorCode::BUSY);
        let mut over = TcpStream::connect(server.local_addr()).unwrap();
        over.set_read_timeout(Some(PATIENCE)).unwrap();
        let f = wire::read_frame(&mut over, MAX_RESPONSE_FRAME).unwrap();
        refused(Response::decode(f.kind, &f.body).unwrap(), ErrorCode::BUSY);

        drop(extra);
        drop(clients);
        gate.wait_saw_close(N);
        gate.release();
        wait_for("every slot", || server.connections() == 0);
        assert_eq!(gate.asks(), round * 2 * N, "a SELECT scanned on");
    }
    // all N fit at once again, and all are answered
    gate.hold(2);
    let mut clients: Vec<Raw> = (0..N).map(|_| Raw::open(&server)).collect();
    for c in &mut clients {
        c.send(&[(7, sql(SCAN))]);
    }
    gate.wait_held(N);
    gate.release();
    for c in &mut clients {
        whole_scan(c.recv(), 7);
    }
}

#[test]
fn a_half_closed_client_gets_no_answer_to_its_select() {
    let (_e, server, gate) = start(|_| {});
    gate.hold(3);
    let mut c = Raw::open(&server);
    c.send(&[(1, sql(SCAN))]);
    gate.wait_held(1);
    c.0.shutdown(Shutdown::Write).unwrap();
    gate.wait_saw_close(1);
    gate.release();
    assert_eq!(c.rest(), b"");
    assert_eq!(gate.asks(), 3);
    wait_for("the slot", || server.connections() == 0);
}

#[test]
fn a_sql_write_from_a_half_closed_client_runs_and_is_answered() {
    let (e, server, gate) = start(|_| {});
    let mut c = Raw::open(&server);
    c.send(&[(1, sql("UPDATE t SET n = 5 WHERE id = '0007'"))]);
    c.0.shutdown(Shutdown::Write).unwrap();
    let (id, r) = c.recv();
    assert_eq!(id, 1);
    assert!(matches!(r, Response::Value(Some(_))), "{r:?}");
    assert_eq!(c.rest(), b"");
    assert_eq!(gate.asks(), 0);
    let doc = e.doc_get("t", "0007").unwrap().unwrap();
    assert!(format!("{doc:?}").contains('5'), "{doc:?}");
}

#[test]
fn requests_pipelined_behind_a_select_are_answered_in_order() {
    let (_e, server, gate) = start(|_| {});
    gate.hold(3);
    let mut c = Raw::open(&server);
    c.send(&[(1, sql(SCAN)), (2, sql(SCAN)), (3, Request::Ping)]);
    gate.wait_held(1);
    gate.release();
    whole_scan(c.recv(), 1);
    whole_scan(c.recv(), 2);
    assert_eq!(c.recv(), (3, Response::Pong));
    c.send(&[(4, Request::Ping)]);
    assert_eq!(c.recv(), (4, Response::Pong));
}

#[test]
fn a_close_behind_pipelined_requests_cancels_only_the_last_select() {
    let (_e, server, gate) = start(|_| {});
    gate.hold(2);
    let mut c = Raw::open(&server);
    c.send(&[(1, sql(SCAN)), (2, Request::Ping), (3, sql(SCAN))]);
    c.0.shutdown(Shutdown::Write).unwrap();
    gate.wait_held(1);
    gate.hold(WHOLE_SCAN + 2); // the second page of the last SELECT
    whole_scan(c.recv(), 1);
    assert_eq!(c.recv(), (2, Response::Pong));
    // it sees the close on its first page, or on the second at the latest
    wait_for("the last SELECT", || {
        server.connections() == 0 || gate.saw_close.load(Ordering::SeqCst) == 1
    });
    gate.release();
    assert_eq!(c.rest(), b"");
    assert!(gate.asks() <= WHOLE_SCAN + 2, "{}", gate.asks());
}

#[test]
fn a_select_running_when_the_server_stops_is_still_answered() {
    let (_e, server, gate) = start(|_| {});
    gate.hold(2);
    let mut c = Raw::open(&server);
    c.send(&[(1, sql(SCAN))]);
    gate.wait_held(1);
    thread::scope(|s| {
        s.spawn(|| server.shutdown());
        // the SELECT's next ask finds the reading side shut by the server
        gate.wait_saw_close(1);
        gate.release();
        whole_scan(c.recv(), 1);
        let (id, r) = c.recv();
        assert_eq!(id, 0);
        refused(r, ErrorCode::SHUTTING_DOWN);
        assert_eq!(c.rest(), b"");
    });
    assert_eq!(gate.asks(), WHOLE_SCAN);
    assert_eq!(server.connections(), 0);
}

#[test]
fn an_idle_connection_still_blocks_after_a_select() {
    let (_e, server, gate) = start(|_| {});
    let mut c = Raw::open(&server);
    for id in 1..=3 {
        c.send(&[(id, sql(SCAN))]);
        whole_scan(c.recv(), id);
        let before = gate.reads.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(200));
        // one blocked read; a stream left nonblocking reads thousands of times
        let reads = gate.reads.load(Ordering::SeqCst) - before;
        assert!(reads <= 3, "{reads} reads while idle");
        assert_eq!(server.connections(), 1);
    }
    assert_eq!(gate.asks(), 3 * WHOLE_SCAN);
    c.send(&[(9, Request::Ping)]);
    assert_eq!(c.recv(), (9, Response::Pong));
}

#[test]
fn a_cancel_leaves_other_clients_selects_and_writes_alone() {
    let (_e, server, gate) = start(|_| {});
    gate.hold(2);
    let mut leaver = Raw::open(&server);
    let mut stayer = Raw::open(&server);
    leaver.send(&[(1, sql(SCAN))]);
    stayer.send(&[(1, sql(SCAN))]);
    gate.wait_held(2);
    let mut writer = Client::connect(server.local_addr()).unwrap();
    for i in 0..50 {
        if i == 25 {
            leaver.0.shutdown(Shutdown::Both).unwrap();
            gate.wait_saw_close(1);
            gate.release();
        }
        writer.insert("w", &format!("{i}"), r#"{"n":1}"#).unwrap();
    }
    whole_scan(stayer.recv(), 1);
    wait_for("the leaver's slot", || server.connections() == 2);
    assert_eq!(gate.asks(), 2 + WHOLE_SCAN);
    for i in 0..50 {
        assert!(writer.get_doc("w", &format!("{i}")).unwrap().is_some());
    }
}

#[test]
fn a_read_only_users_select_can_be_cancelled() {
    const PASSWORD: &str = "correct horse";
    let mut users = UsersFile::new(&std_env(), MIN_ITERATIONS).unwrap();
    users.set_password(&std_env(), "agent", PASSWORD).unwrap();
    assert!(users.set_readonly("agent", true));
    let (_e, server, gate) = start(|c| c.users = Some(Arc::new(users)));
    let login =
        || Client::connect_with(server.local_addr(), Options::new().login("agent", PASSWORD));

    gate.hold(2);
    let mut c = login().unwrap();
    let cancel = c.interrupt_handle().unwrap();
    let query = thread::spawn(move || c.sql(SCAN, "[]"));
    gate.wait_held(1);
    cancel();
    gate.wait_saw_close(1);
    gate.release();
    assert!(query.join().unwrap().is_err());
    wait_for("the slot", || server.connections() == 0);
    assert_eq!(gate.asks(), 2, "scanned on, or sent the SELECT again");
    assert_eq!(server.unauthenticated(), 0);

    let mut c = login().unwrap();
    assert!(c.sql(SCAN, "[]").unwrap().contains(r#""scanned":1000"#));
    let e = c.sql("DELETE FROM t WHERE id = '0001'", "[]").unwrap_err();
    assert_eq!(e.code(), Some(ErrorCode::READ_ONLY), "{e:?}");
}

#[test]
fn clients_leaving_at_any_moment_never_wedge_the_server() {
    let (_e, server, _gate) = start(|c| c.max_connections = 16);
    thread::scope(|s| {
        for t in 0..8u64 {
            let server = &server;
            s.spawn(move || {
                for i in 0..25u64 {
                    let mut c = Raw::open(server);
                    c.send(&[(1, sql(SCAN))]);
                    thread::sleep(Duration::from_micros((t * 31 + i * 197) % 5000));
                    drop(c);
                    // a slot comes back a moment after its client leaves
                    wait_for("a slot", || server.connections() <= 8);
                }
            });
        }
    });
    wait_for("every slot", || server.connections() == 0);
    let mut c = Raw::open(&server);
    c.send(&[(1, sql(SCAN))]);
    whole_scan(c.recv(), 1);
}

#[test]
fn a_close_at_the_first_and_the_last_ask_stops_there() {
    let (_e, server, gate) = start(|_| {});
    for ask in [1, WHOLE_SCAN] {
        let before = gate.asks();
        gate.hold(ask);
        let mut c = Raw::open(&server);
        c.send(&[(1, sql(SCAN))]);
        gate.wait_held(1);
        c.0.shutdown(Shutdown::Write).unwrap();
        gate.wait_saw_close(1);
        gate.release();
        assert_eq!(c.rest(), b"", "answered after a close at ask {ask}");
        wait_for("the slot", || server.connections() == 0);
        assert_eq!(gate.asks() - before, ask);
    }
}

/// A write already sent behind a SELECT runs, and the SELECT before it is
/// answered, however the client closes its writing side.
#[test]
fn a_write_pipelined_behind_a_select_survives_a_half_close() {
    let (e, server, gate) = start(|_| {});
    let mut c = Raw::open(&server);
    c.send(&[
        (1, sql(SCAN)),
        (2, sql("INSERT INTO t (id, n) VALUES ('new', 7)")),
        (3, Request::Ping),
    ]);
    c.0.shutdown(Shutdown::Write).unwrap();
    whole_scan(c.recv(), 1);
    assert!(matches!(c.recv(), (2, Response::Value(Some(_)))));
    assert_eq!(c.recv(), (3, Response::Pong));
    assert_eq!(c.rest(), b"");
    assert_eq!(gate.asks(), WHOLE_SCAN);
    assert!(e.doc_get("t", "new").unwrap().is_some());
}

/// Half a frame behind a SELECT counts as waiting bytes, never as a request.
#[test]
fn a_truncated_write_behind_a_select_never_runs() {
    let (e, server, _gate) = start(|_| {});
    let mut c = Raw::open(&server);
    let mut bytes = sql(SCAN).encode(1);
    let write = sql("DELETE FROM t WHERE id = '0001'").encode(2);
    bytes.extend_from_slice(&write[..write.len() - 1]);
    c.0.write_all(&bytes).unwrap();
    c.0.shutdown(Shutdown::Write).unwrap();
    whole_scan(c.recv(), 1);
    assert_eq!(c.rest(), b"");
    wait_for("the slot", || server.connections() == 0);
    assert!(e.doc_get("t", "0001").unwrap().is_some());
}
