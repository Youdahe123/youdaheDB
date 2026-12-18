//! The bundled youdahedb-server: started on launch, watched, stopped on quit.
//!
//! The server gets `--listen 127.0.0.1:0`, so it never collides with another
//! server on the machine; the address it picked comes from its
//! "serving DIR on ADDR" line. Its data lives in the app-data folder and it
//! always runs with a users file, so every connection logs in.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use youdaheDB::client::{Client, Options, Retry};
use youdaheDB::server::is_loopback_addr;

use crate::credential::{self, Credential};

const SERVER: &str = "youdahedb-server";
/// How long a stopping server gets after the signal before it's killed.
const STOP_GRACE: Duration = Duration::from_secs(5);
const LOG_LINES: usize = 1000;
const DEFAULT_PORT: u16 = 7878;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

#[derive(Clone)]
enum Target {
    Local,
    Remote {
        addr: String,
        login: Option<(String, String)>,
    },
}

#[derive(Default, Clone, Serialize)]
pub struct Health {
    pub reachable: bool,
    pub ping_ms: Option<f64>,
    pub protocol: u16,
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct LogLine {
    pub seq: u64,
    /// milliseconds since the Unix epoch
    pub ms: u64,
    pub level: &'static str,
    pub src: &'static str,
    pub msg: String,
}

/// What the window shows. Never holds a password.
#[derive(Serialize)]
pub struct Snapshot {
    pub phase: Phase,
    pub pid: Option<u32>,
    pub addr: Option<String>,
    pub version: Option<String>,
    pub app_dir: String,
    pub data_dir: String,
    pub local_name: String,
    pub users_file: String,
    pub user: Option<String>,
    pub error: Option<String>,
    pub uptime_s: Option<u64>,
    pub target: TargetView,
    pub health: Health,
}

#[derive(Serialize)]
pub struct TargetView {
    pub kind: &'static str,
    pub addr: Option<String>,
    pub user: Option<String>,
    pub loopback: bool,
}

/// The answer to a successful connect.
#[derive(Serialize)]
pub struct Connected {
    pub addr: String,
    pub loopback: bool,
    pub protocol: u16,
    pub ping_ms: f64,
}

/// Where to reach the server the window talks to. `key` changes whenever
/// the server or the login does, so a cached connection knows it's stale.
pub struct Endpoint {
    pub key: String,
    pub addr: String,
    pub login: Option<(String, String)>,
}

struct Paths {
    app_dir: PathBuf,
    data_dir: PathBuf,
    users_file: PathBuf,
    credential: PathBuf,
    pid_file: PathBuf,
    server_bin: PathBuf,
}

struct Inner {
    local_name: String,
    phase: Phase,
    child: Option<Child>,
    pid: Option<u32>,
    addr: Option<SocketAddr>,
    version: Option<String>,
    error: Option<String>,
    last_stderr: Option<String>,
    started: Option<Instant>,
    // bumped on every start, so a dead server's reader threads can't
    // touch the state of the next one
    generation: u64,
    credential: Option<Credential>,
    target: Target,
    health: Health,
}

struct Logs {
    lines: VecDeque<LogLine>,
    next: u64,
}

struct Shared {
    lifecycle: Mutex<()>,
    // held while credential.json is written, so writes land in order
    files: Mutex<()>,
    paths: Paths,
    inner: Mutex<Inner>,
    logs: Mutex<Logs>,
}

#[derive(Clone)]
pub struct Sidecar(Arc<Shared>);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A command with no console window on Windows.
fn command(bin: &Path) -> Command {
    #[allow(unused_mut)]
    let mut c = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

impl Sidecar {
    /// `app_dir` is the OS app-data folder for this app.
    pub fn new(app_dir: PathBuf) -> Sidecar {
        let server_bin = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_default()
            .join(format!("{SERVER}{}", std::env::consts::EXE_SUFFIX));
        let paths = Paths {
            data_dir: app_dir.join("data"),
            users_file: app_dir.join("users"),
            credential: app_dir.join("credential.json"),
            pid_file: app_dir.join("server.pid"),
            server_bin,
            app_dir,
        };
        Sidecar(Arc::new(Shared {
            paths,
            lifecycle: Mutex::new(()),
            files: Mutex::new(()),
            inner: Mutex::new(Inner {
                local_name: "local".into(),
                phase: Phase::Starting,
                child: None,
                pid: None,
                addr: None,
                version: None,
                error: None,
                last_stderr: None,
                started: None,
                generation: 0,
                credential: None,
                target: Target::Local,
                health: Health::default(),
            }),
            logs: Mutex::new(Logs {
                lines: VecDeque::new(),
                next: 1,
            }),
        }))
    }

    /// Starts the server in the background and the thread that watches it.
    pub fn launch(&self) {
        let s = self.clone();
        thread::spawn(move || s.start());
        let s = self.clone();
        thread::spawn(move || s.watch());
    }

    pub fn log(&self, level: &'static str, src: &'static str, msg: impl Into<String>) {
        let mut logs = lock(&self.0.logs);
        let seq = logs.next;
        logs.next += 1;
        logs.lines.push_back(LogLine {
            seq,
            ms: now_ms(),
            level,
            src,
            msg: msg.into(),
        });
        while logs.lines.len() > LOG_LINES {
            logs.lines.pop_front();
        }
    }

    /// Log lines after `after` (a `seq`), oldest first.
    pub fn logs_after(&self, after: u64) -> Vec<LogLine> {
        lock(&self.0.logs)
            .lines
            .iter()
            .filter(|l| l.seq > after)
            .cloned()
            .collect()
    }

    pub fn snapshot(&self) -> Snapshot {
        let p = &self.0.paths;
        let i = lock(&self.0.inner);
        let target = match &i.target {
            Target::Local => TargetView {
                kind: "local",
                addr: i.addr.map(|a| a.to_string()),
                user: i.credential.as_ref().map(|c| c.user.clone()),
                loopback: true,
            },
            Target::Remote { addr, login } => TargetView {
                kind: "remote",
                addr: Some(addr.clone()),
                user: login.as_ref().map(|(u, _)| u.clone()),
                loopback: resolves_to_loopback(addr),
            },
        };
        Snapshot {
            phase: i.phase,
            pid: i.pid,
            addr: i.addr.map(|a| a.to_string()),
            version: i.version.clone(),
            app_dir: p.app_dir.display().to_string(),
            local_name: i.local_name.clone(),
            data_dir: self.directory(&i.local_name).display().to_string(),
            users_file: p.users_file.display().to_string(),
            user: i.credential.as_ref().map(|c| c.user.clone()),
            error: i.error.clone(),
            uptime_s: match i.phase {
                Phase::Running => i.started.map(|t| t.elapsed().as_secs()),
                _ => None,
            },
            target,
            health: i.health.clone(),
        }
    }

    /// Starts the server unless it's already up. Errors land in the state.
    pub fn start(&self) {
        let _guard = lock(&self.0.lifecycle);
        self.start_locked();
    }
    fn start_locked(&self) {
        {
            let mut i = lock(&self.0.inner);
            if i.child.is_some() {
                return;
            }
            i.phase = Phase::Starting;
            i.error = None;
            i.last_stderr = None;
            i.addr = None;
            i.generation += 1;
        }
        if let Err(e) = self.try_start() {
            self.log("ERROR", "app", e.clone());
            let mut i = lock(&self.0.inner);
            i.phase = Phase::Failed;
            i.error = Some(e);
        }
    }

    fn try_start(&self) -> Result<(), String> {
        let p = &self.0.paths;
        fs::create_dir_all(&p.app_dir)
            .and_then(|_| credential::make_private_dir(&p.app_dir))
            .map_err(|e| format!("can't create {}: {e}", p.app_dir.display()))?;
        if !p.server_bin.is_file() {
            return Err(format!(
                "the bundled server is missing: {} (run app/scripts/sidecar.sh)",
                p.server_bin.display()
            ));
        }
        let version = self.server_version()?;
        lock(&self.0.inner).version = Some(version);
        self.reap_stale();
        let cred = self.ensure_login()?;

        let mut child = command(&p.server_bin)
            .arg("--dir")
            .arg(self.directory(&lock(&self.0.inner).local_name))
            .args(["--listen", "127.0.0.1:0"])
            .arg("--users-file")
            .arg(&p.users_file)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("can't start {}: {e}", p.server_bin.display()))?;
        let pid = child.id();
        let _ = fs::write(&p.pid_file, pid.to_string());
        self.log("INFO", "app", format!("started {SERVER} (pid {pid})"));

        let mut i = lock(&self.0.inner);
        let gen = i.generation;
        if let Some(out) = child.stdout.take() {
            let s = self.clone();
            thread::spawn(move || s.read_output(gen, out, false));
        }
        if let Some(err) = child.stderr.take() {
            let s = self.clone();
            thread::spawn(move || s.read_output(gen, err, true));
        }
        i.child = Some(child);
        i.pid = Some(pid);
        i.started = Some(Instant::now());
        i.credential = Some(cred);
        Ok(())
    }

    fn server_version(&self) -> Result<String, String> {
        let bin = &self.0.paths.server_bin;
        let out = command(bin)
            .arg("--version")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("can't run {}: {e}", bin.display()))?;
        let text = String::from_utf8_lossy(&out.stdout);
        let v = text.trim();
        Ok(v.strip_prefix(SERVER)
            .map(str::trim)
            .unwrap_or(v)
            .to_string())
    }

    /// The saved admin login. On first run, or if the saved one is gone,
    /// makes one with the server's own `--add-user` (password on stdin).
    fn ensure_login(&self) -> Result<Credential, String> {
        let p = &self.0.paths;
        if p.users_file.exists() {
            match Credential::load(&p.credential) {
                Ok(Some(c)) => return Ok(c),
                Ok(None) => {}
                Err(e) => return Err(format!("can't read {}: {e}", p.credential.display())),
            }
        }
        let cred = Credential::generate().map_err(|e| e.to_string())?;
        let mut child = command(&p.server_bin)
            .arg("--users-file")
            .arg(&p.users_file)
            .args(["--add-user", &cred.user])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("can't run {}: {e}", p.server_bin.display()))?;
        if let Some(mut stdin) = child.stdin.take() {
            // the server reads the first line; dropping stdin closes it
            let _ = writeln!(stdin, "{}", cred.password);
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("can't run {}: {e}", p.server_bin.display()))?;
        if !out.status.success() {
            return Err(format!(
                "couldn't create the admin user: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let saved = {
            let _files = lock(&self.0.files);
            cred.save(&p.credential)
        };
        saved.map_err(|e| format!("can't save the login to {}: {e}", p.credential.display()))?;
        self.log(
            "INFO",
            "app",
            format!(
                "created user {} in {}; its password is in {}",
                cred.user,
                p.users_file.display(),
                p.credential.display()
            ),
        );
        Ok(cred)
    }

    /// Stops a server left running by an app that crashed, so this one can
    /// open the data directory. Only a process that is youdahedb-server.
    fn reap_stale(&self) {
        let pid_file = &self.0.paths.pid_file;
        let Some(pid) = fs::read_to_string(pid_file)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
        else {
            return;
        };
        if os::is_server(pid) {
            self.log(
                "WARN",
                "app",
                format!("stopping {SERVER} pid {pid} left from an earlier run"),
            );
            os::stop_pid(pid, STOP_GRACE);
        }
        let _ = fs::remove_file(pid_file);
    }

    fn read_output(&self, gen: u64, stream: impl Read, stderr: bool) {
        let prefix = format!("{SERVER}: ");
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            let line = line.strip_prefix(&prefix).unwrap_or(&line).to_string();
            if line.is_empty() {
                continue;
            }
            let mut level = "INFO";
            let mut serving = None;
            {
                let mut i = lock(&self.0.inner);
                if i.generation != gen {
                    return;
                }
                if stderr {
                    level = if line.contains("WARNING") {
                        "WARN"
                    } else {
                        "ERROR"
                    };
                    i.last_stderr = Some(line.clone());
                } else if let Some(addr) = line
                    .strip_prefix("serving ")
                    .and_then(|r| r.rsplit_once(" on "))
                    .and_then(|(_, a)| a.trim().parse::<SocketAddr>().ok())
                {
                    i.addr = Some(addr);
                    if i.phase == Phase::Starting {
                        i.phase = Phase::Running;
                    }
                    serving = i
                        .credential
                        .clone()
                        .zip(i.pid)
                        .map(|(c, pid)| (c, addr.port(), pid));
                }
            }
            self.log(level, "server", line);
            if let Some((cred, port, pid)) = serving {
                self.publish_port(gen, &cred, port, pid);
            }
        }
    }

    /// Rewrites credential.json with the port this server picked, so the
    /// SDKs' `Client.desktop()` finds it without being told.
    /// Skipped if that server is no longer the current one, so an older
    /// start can't overwrite a newer port.
    fn publish_port(&self, gen: u64, cred: &Credential, port: u16, pid: u32) {
        let path = &self.0.paths.credential;
        let _files = lock(&self.0.files);
        {
            let i = lock(&self.0.inner);
            if i.generation != gen || i.child.is_none() {
                return;
            }
        }
        match cred.publish(path, port, pid, env!("CARGO_PKG_VERSION")) {
            Ok(()) => self.log(
                "INFO",
                "app",
                format!("Client.desktop() will connect to port {port}"),
            ),
            Err(e) => self.log(
                "WARN",
                "app",
                format!("can't write the port to {}: {e}", path.display()),
            ),
        }
    }

    /// After a clean stop: the login alone again, with no port to a
    /// server that's gone.
    fn unpublish_port(&self) {
        let _files = lock(&self.0.files);
        let cred = {
            let i = lock(&self.0.inner);
            if i.child.is_some() {
                return;
            }
            i.credential.clone()
        };
        let path = &self.0.paths.credential;
        if let Some(cred) = cred {
            if let Err(e) = cred.save(path) {
                self.log(
                    "WARN",
                    "app",
                    format!("can't clear the port in {}: {e}", path.display()),
                );
            }
        }
    }

    /// Stops the server: a signal first (SIGTERM on unix), then a kill if
    /// it's still there after [`STOP_GRACE`]. Every write the server
    /// acknowledged is already fsynced in its WAL, so either way is safe.
    pub fn stop(&self) {
        let _guard = lock(&self.0.lifecycle);
        self.stop_locked();
    }
    fn stop_locked(&self) {
        let child = {
            let mut i = lock(&self.0.inner);
            if i.child.is_some() {
                i.phase = Phase::Stopping;
            }
            i.child.take()
        };
        if let Some(mut child) = child {
            let pid = child.id();
            let how = os::stop_child(&mut child, STOP_GRACE);
            self.log(
                "INFO",
                "app",
                format!("stopped {SERVER} (pid {pid}, {how})"),
            );
        }
        let _ = fs::remove_file(&self.0.paths.pid_file);
        self.unpublish_port();
        let mut i = lock(&self.0.inner);
        if i.child.is_none() {
            i.phase = Phase::Stopped;
            i.pid = None;
            i.addr = None;
            i.started = None;
        }
    }

    /// The total size of the files in the local data folder.
    pub fn data_dir_bytes(&self) -> Result<u64, String> {
        fn walk(dir: &Path) -> io::Result<u64> {
            let mut n = 0;
            for e in fs::read_dir(dir)? {
                let e = e?;
                let t = e.file_type()?;
                if t.is_dir() {
                    n += walk(&e.path())?;
                } else if t.is_file() {
                    n += e.metadata()?.len();
                }
            }
            Ok(n)
        }
        let dir = &self.directory(&lock(&self.0.inner).local_name);
        walk(dir).map_err(|e| format!("{}: {e}", dir.display()))
    }

    pub fn restart(&self) {
        let _guard = lock(&self.0.lifecycle);
        self.stop_locked();
        self.start_locked();
    }

    fn directory(&self, name: &str) -> PathBuf {
        let paths = &self.0.paths;
        if name == "local" {
            paths.data_dir.clone()
        } else {
            paths.app_dir.join("databases").join(name)
        }
    }

    pub fn databases(&self) -> Result<Vec<String>, String> {
        let root = self.0.paths.app_dir.join("databases");
        fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        let mut names = vec![];
        for item in fs::read_dir(root).map_err(|e| e.to_string())? {
            let item = item.map_err(|e| e.to_string())?;
            if item.file_type().map_err(|e| e.to_string())?.is_dir() {
                if let Ok(name) = item.file_name().into_string() {
                    names.push(name);
                }
            }
        }
        names.sort();
        names.insert(0, "local".into());
        Ok(names)
    }

    pub fn switch_database(&self, name: String, create: bool) -> Result<(), String> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return Err("Use 1–64 letters, numbers, underscores or hyphens.".into());
        }
        let _guard = lock(&self.0.lifecycle);
        let names = self.databases()?;
        if create {
            if names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
                return Err("That database already exists.".into());
            }
            fs::create_dir(self.directory(&name)).map_err(|e| e.to_string())?;
        } else if !names.contains(&name) {
            return Err("Unknown local database.".into());
        }
        self.stop_locked();
        {
            let mut i = lock(&self.0.inner);
            i.local_name = name;
            i.target = Target::Local;
            i.health = Health::default();
        }
        self.start_locked();
        let i = lock(&self.0.inner);
        if let Some(e) = &i.error {
            return Err(e.clone());
        }
        Ok(())
    }

    /// Tries `addr` (host:port, port 7878 if left out) and, if it answers a
    /// ping, makes it the server this window talks to.
    pub fn connect_remote(
        &self,
        addr: &str,
        user: &str,
        password: &str,
    ) -> Result<Connected, String> {
        let addr = addr.trim();
        if addr.is_empty() {
            return Err("enter an address, like 127.0.0.1:7878".into());
        }
        let addr = if addr.parse::<SocketAddr>().is_ok() || has_port(addr) {
            addr.to_string()
        } else {
            format!("{addr}:{DEFAULT_PORT}")
        };
        let login = (!user.is_empty()).then(|| (user.to_string(), password.to_string()));
        let mut client = open(&addr, login.as_ref()).map_err(|e| format!("{addr}: {e}"))?;
        let t = Instant::now();
        client.ping().map_err(|e| format!("{addr}: {e}"))?;
        let ping_ms = t.elapsed().as_secs_f64() * 1000.0;
        let loopback = resolves_to_loopback(&addr);
        self.log(
            if loopback { "INFO" } else { "WARN" },
            "app",
            if loopback {
                format!("connected to {addr}")
            } else {
                format!("connected to {addr} without TLS: traffic can be read on the network")
            },
        );
        let protocol = client.protocol_version();
        let mut i = lock(&self.0.inner);
        i.target = Target::Remote {
            addr: addr.clone(),
            login,
        };
        i.health = Health {
            reachable: true,
            ping_ms: Some(ping_ms),
            protocol,
            error: None,
        };
        Ok(Connected {
            addr,
            loopback,
            protocol,
            ping_ms,
        })
    }

    pub fn use_local(&self) {
        let mut i = lock(&self.0.inner);
        if matches!(i.target, Target::Remote { .. }) {
            i.target = Target::Local;
            i.health = Health::default();
            drop(i);
            self.log("INFO", "app", "back to the local server");
        }
    }

    /// The server the window talks to, if it can be reached now: the
    /// local one once it runs, or the remote one picked by the user.
    pub fn endpoint(&self) -> Option<Endpoint> {
        let i = lock(&self.0.inner);
        match &i.target {
            Target::Local => match (i.phase, i.addr, &i.credential) {
                (Phase::Running, Some(a), Some(c)) => Some(Endpoint {
                    key: format!("local {a}"),
                    addr: a.to_string(),
                    login: Some((c.user.clone(), c.password.clone())),
                }),
                _ => None,
            },
            Target::Remote { addr, login } => Some(Endpoint {
                key: format!("remote {addr} {}", login.as_ref().map_or("", |l| &l.0)),
                addr: addr.clone(),
                login: login.clone(),
            }),
        }
    }

    /// Once a second: notices a server that exited on its own, and pings
    /// the server the window talks to over one logged-in connection.
    fn watch(&self) {
        let mut conn: Option<(String, Client)> = None;
        loop {
            thread::sleep(Duration::from_secs(1));
            self.reap_exited();

            let Some(Endpoint { key, addr, login }) = self.endpoint() else {
                // the local server isn't up: nothing to ping
                conn = None;
                lock(&self.0.inner).health = Health::default();
                continue;
            };
            if conn.as_ref().map(|(k, _)| k) != Some(&key) {
                conn = None;
            }
            let result = match &mut conn {
                Some((_, c)) => ping(c),
                None => match open(&addr, login.as_ref()) {
                    Ok(mut c) => {
                        let r = ping(&mut c);
                        conn = Some((key.clone(), c));
                        r
                    }
                    Err(e) => Err(e.to_string()),
                },
            };
            let protocol = conn.as_ref().map_or(0, |(_, c)| c.protocol_version());
            // the target may have changed while this ping ran
            let same = self.endpoint().is_some_and(|e| e.key == key);
            let mut i = lock(&self.0.inner);
            if same {
                i.health = match result {
                    Ok(ms) => Health {
                        reachable: true,
                        ping_ms: Some(ms),
                        protocol,
                        error: None,
                    },
                    Err(e) => Health {
                        reachable: false,
                        ping_ms: None,
                        protocol: 0,
                        error: Some(e),
                    },
                };
            }
        }
    }

    fn reap_exited(&self) {
        let mut i = lock(&self.0.inner);
        let Some(child) = i.child.as_mut() else {
            return;
        };
        let status = match child.try_wait() {
            Ok(Some(status)) => status,
            _ => return,
        };
        i.child = None;
        i.pid = None;
        i.addr = None;
        i.started = None;
        let mut msg = format!("the server exited ({status})");
        if let Some(last) = &i.last_stderr {
            msg.push_str(": ");
            msg.push_str(last);
        }
        i.phase = Phase::Failed;
        i.error = Some(msg.clone());
        drop(i);
        let _ = fs::remove_file(&self.0.paths.pid_file);
        self.log("ERROR", "app", msg);
    }
}

fn open(addr: &str, login: Option<&(String, String)>) -> io::Result<Client> {
    let mut opts = Options::new()
        .retry(Retry::none())
        .connect_timeout(Duration::from_secs(2))
        .io_timeout(Duration::from_secs(5));
    if let Some((user, password)) = login {
        opts = opts.login(user, password);
    }
    Client::connect_with(addr, opts).map_err(io::Error::other)
}

fn ping(c: &mut Client) -> Result<f64, String> {
    let t = Instant::now();
    c.ping().map_err(|e| e.to_string())?;
    Ok(t.elapsed().as_secs_f64() * 1000.0)
}

fn has_port(addr: &str) -> bool {
    match addr.rsplit_once(':') {
        // "[::1]:7878" or "host:7878"; a bare IPv6 address has more colons
        Some((host, port)) => {
            port.parse::<u16>().is_ok() && (host.ends_with(']') || !host.contains(':'))
        }
        None => false,
    }
}

/// Whether every address `addr` resolves to is on this machine.
fn resolves_to_loopback(addr: &str) -> bool {
    match addr.to_socket_addrs() {
        Ok(addrs) => {
            let addrs: Vec<_> = addrs.collect();
            !addrs.is_empty() && addrs.iter().all(is_loopback_addr)
        }
        Err(_) => false,
    }
}

#[cfg(unix)]
mod os {
    use std::process::{Child, Command};
    use std::thread;
    use std::time::{Duration, Instant};

    fn signal(pid: u32, sig: i32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        // SAFETY: kill(2) takes plain integers and touches no memory of ours
        unsafe { libc::kill(pid, sig) == 0 }
    }

    pub fn is_server(pid: u32) -> bool {
        if !signal(pid, 0) {
            return false;
        }
        Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .ends_with(super::SERVER)
            })
            .unwrap_or(false)
    }

    pub fn stop_pid(pid: u32, grace: Duration) {
        signal(pid, libc::SIGTERM);
        let end = Instant::now() + grace;
        while Instant::now() < end {
            if !signal(pid, 0) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        signal(pid, libc::SIGKILL);
    }

    /// SIGTERM, wait up to `grace`, then SIGKILL. Says which it took.
    pub fn stop_child(child: &mut Child, grace: Duration) -> &'static str {
        if let Ok(Some(_)) = child.try_wait() {
            return "had exited";
        }
        signal(child.id(), libc::SIGTERM);
        let end = Instant::now() + grace;
        while Instant::now() < end {
            if let Ok(Some(_)) = child.try_wait() {
                return "SIGTERM";
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        "killed after the grace period"
    }
}

#[cfg(windows)]
mod os {
    use std::process::Child;
    use std::time::Duration;

    use super::command;

    // Windows has no SIGTERM for a process with no console or window:
    // TerminateProcess is the stop. The server's WAL makes that safe.
    pub fn is_server(pid: u32) -> bool {
        command(std::path::Path::new("tasklist"))
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .to_ascii_lowercase()
                    .contains(&format!("\"{}.exe\"", super::SERVER))
            })
            .unwrap_or(false)
    }

    pub fn stop_pid(pid: u32, _grace: Duration) {
        let _ = command(std::path::Path::new("taskkill"))
            .args(["/PID", &pid.to_string(), "/F"])
            .output();
    }

    pub fn stop_child(child: &mut Child, _grace: Duration) -> &'static str {
        if let Ok(Some(_)) = child.try_wait() {
            return "had exited";
        }
        let _ = child.kill();
        let _ = child.wait();
        "terminated"
    }
}

#[cfg(test)]
impl Sidecar {
    pub fn test_binary(&mut self, path: PathBuf) {
        Arc::get_mut(&mut self.0).unwrap().paths.server_bin = path;
    }
}
