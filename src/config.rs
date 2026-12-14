//! Configuration (#22): defaults, then a config file, then command-line
//! flags, then one validation pass before anything is opened or bound.
//!
//! The file is a strict subset of TOML, parsed here with no dependencies:
//! `[section]` headers, `key = value` lines, `#` comments, double-quoted
//! strings (escapes `\"` `\\` `\n` `\t`), decimal integers (`_` allowed
//! between digits), and `true` / `false`. Everything else TOML has (arrays,
//! inline tables, floats, dates, literal and multi-line strings, dotted or
//! quoted keys) is an error, as are unknown sections and keys, so a typo is
//! never silently ignored. A leading UTF-8 byte order mark is skipped.
//!
//! Sizes are a number of bytes or a string with a binary unit: `"64KiB"`,
//! `"4MiB"`, `"1GiB"`, `"1TiB"`. Durations are a string with a unit:
//! `"500ms"`, `"10s"`, `"5m"`, `"1h"`.
//!
//! ```
//! use youdaheDB::config::Config;
//!
//! let cfg = Config::parse("[storage]\nmemtable_size = \"8MiB\"\n", "db.toml").unwrap();
//! cfg.validate().unwrap();
//! assert_eq!(cfg.storage.memtable_size, 8 << 20);
//! // what --print-config prints, and it reads back the same
//! assert_eq!(Config::parse(&cfg.to_toml(), "out").unwrap(), cfg);
//! ```

use std::collections::BTreeMap;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use crate::log::{Format, Level};
use crate::server::{is_loopback_addr, ServerConfig};
use crate::wire::MAX_RESPONSE_FRAME;

/// The most a config file may hold; a bigger one is refused before parsing.
pub const MAX_CONFIG_FILE: u64 = 1 << 20;

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const TIB: u64 = 1 << 40;

/// Every setting. [`Config::default`] is what the server runs with when
/// nothing is configured.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub storage: StorageConfig,
    pub compaction: CompactionConfig,
    pub server: ServerSettings,
    pub log: LogConfig,
    // where each key was last set, for error messages; not compared
    origins: Origins,
}

impl PartialEq for Config {
    fn eq(&self, other: &Self) -> bool {
        self.storage == other.storage
            && self.compaction == other.compaction
            && self.server == other.server
            && self.log == other.log
    }
}

impl Eq for Config {}

/// `[storage]`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageConfig {
    pub dir: String,
    pub memtable_size: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        StorageConfig {
            dir: "./data".into(),
            memtable_size: crate::memtable::DEFAULT_SIZE as u64,
        }
    }
}

/// `[compaction]`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionConfig {
    pub l0_trigger: u64,
    pub l0_stop: u64,
    pub level_base: u64,
    pub level_multiplier: u64,
    pub table_target: u64,
    /// Bytes per second; 0 is unlimited.
    pub rate_limit_per_sec: u64,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        let o = crate::lsm::Options::default();
        CompactionConfig {
            l0_trigger: o.l0_trigger as u64,
            l0_stop: o.l0_stop as u64,
            level_base: o.level_base,
            level_multiplier: o.level_multiplier,
            table_target: o.table_target,
            rate_limit_per_sec: 0,
        }
    }
}

/// `[server]`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerSettings {
    /// `IP:PORT` or `localhost:PORT`; kept as written.
    pub listen: String,
    pub allow_plaintext_remote: bool,
    /// Path of the users file; empty means no authentication.
    pub users_file: String,
    pub max_unauthenticated: u64,
    pub max_unauthenticated_per_ip: u64,
    pub max_connections: u64,
    pub memory_budget: u64,
    pub handshake_timeout: Duration,
    pub idle_timeout: Duration,
    pub frame_timeout: Duration,
    pub write_timeout: Duration,
}

impl Default for ServerSettings {
    fn default() -> Self {
        let s = ServerConfig::default();
        ServerSettings {
            listen: s.listen.to_string(),
            allow_plaintext_remote: s.allow_plaintext_remote,
            users_file: String::new(),
            max_unauthenticated: s.max_unauthenticated as u64,
            max_unauthenticated_per_ip: s.max_unauthenticated_per_ip as u64,
            max_connections: s.max_connections as u64,
            memory_budget: s.memory_budget as u64,
            handshake_timeout: s.handshake_timeout,
            idle_timeout: s.idle_timeout,
            frame_timeout: s.frame_timeout,
            write_timeout: s.write_timeout,
        }
    }
}

/// `[log]` (#47)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogConfig {
    pub level: Level,
    pub format: Format,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Str,
    Bool,
    Count,
    Size,
    Rate,
    Duration,
}

struct Key {
    section: &'static str,
    name: &'static str,
    kind: Kind,
    doc: &'static str,
}

const fn key(section: &'static str, name: &'static str, kind: Kind, doc: &'static str) -> Key {
    Key {
        section,
        name,
        kind,
        doc,
    }
}

/// Every key, in the order `--print-config` writes them. `--help` and the
/// docs come from here, so they can't drift from what the parser accepts.
const KEYS: &[Key] = &[
    key(
        "storage",
        "dir",
        Kind::Str,
        "data directory; created if missing",
    ),
    key(
        "storage",
        "memtable_size",
        Kind::Size,
        "flush the memtable once its keys and values reach this (64KiB..=256MiB); \
         RAM use is about twice this (active + one being flushed)",
    ),
    key(
        "compaction",
        "l0_trigger",
        Kind::Count,
        "merge L0 into L1 once it holds this many tables (2..=64)",
    ),
    key(
        "compaction",
        "l0_stop",
        Kind::Count,
        "writes wait while L0 holds this many tables (above l0_trigger, at most 256)",
    ),
    key(
        "compaction",
        "level_base",
        Kind::Size,
        "size target for L1 (1MiB..=1TiB)",
    ),
    key(
        "compaction",
        "level_multiplier",
        Kind::Count,
        "each level's target is this times the one above (2..=100)",
    ),
    key(
        "compaction",
        "table_target",
        Kind::Size,
        "compaction output table size (64KiB..=level_base)",
    ),
    key(
        "compaction",
        "rate_limit_per_sec",
        Kind::Rate,
        "compaction write rate, \"unlimited\" or at least 64KiB per second; too low and \
         L0 reaches l0_stop and writes stall",
    ),
    key(
        "server",
        "listen",
        Kind::Str,
        "IP:PORT or localhost:PORT; port 0 picks a free one",
    ),
    key(
        "server",
        "allow_plaintext_remote",
        Kind::Bool,
        "listen on a non-loopback address without TLS (traffic and sessions can be \
         read and taken over on the path)",
    ),
    key(
        "server",
        "users_file",
        Kind::Str,
        "users who must log in with SCRAM-SHA-256 (made with --add-user; mode 0600); \
         \"\" means no authentication",
    ),
    key(
        "server",
        "max_unauthenticated",
        Kind::Count,
        "with users: connections still logging in, at most (1..=8192; max_connections \
         still applies)",
    ),
    key(
        "server",
        "max_unauthenticated_per_ip",
        Kind::Count,
        "with users: connections logging in from one IPv4 address or IPv6 /64 \
         (1..=8192; the lower cap applies)",
    ),
    key(
        "server",
        "max_connections",
        Kind::Count,
        "connections served at once, one thread each (1..=8192)",
    ),
    key(
        "server",
        "memory_budget",
        Kind::Size,
        "bytes all connections may hold for requests and SCAN pages (at least two \
         SCAN pages, about 9.3MiB; at most 64GiB); memtables are not counted",
    ),
    key(
        "server",
        "handshake_timeout",
        Kind::Duration,
        "time from connecting to a complete Hello (1s..=24h)",
    ),
    key(
        "server",
        "idle_timeout",
        Kind::Duration,
        "time a connection may sit between requests (1s..=24h)",
    ),
    key(
        "server",
        "frame_timeout",
        Kind::Duration,
        "time to receive the rest of a frame (1s..=24h)",
    ),
    key(
        "server",
        "write_timeout",
        Kind::Duration,
        "time to write a whole response (1s..=24h)",
    ),
    key(
        "log",
        "level",
        Kind::Str,
        "lowest level written: \"error\", \"warn\", \"info\" or \"debug\"",
    ),
    key(
        "log",
        "format",
        Kind::Str,
        "\"text\" (key=value) or \"json\" (one object per line)",
    ),
];

const SECTIONS: &[&str] = &["storage", "compaction", "server", "log"];

fn find_key(section: &str, name: &str) -> Option<&'static Key> {
    KEYS.iter().find(|k| k.section == section && k.name == name)
}

/// A setting that could not be read or is out of range. Says where it came
/// from: `file:line`, a flag, or the defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub at: Option<String>,
    pub key: Option<String>,
    pub msg: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(at) = &self.at {
            write!(f, "{at}: ")?;
        }
        if let Some(key) = &self.key {
            write!(f, "{key}: ")?;
        }
        f.write_str(&self.msg)
    }
}

impl std::error::Error for ConfigError {}

impl From<ConfigError> for std::io::Error {
    fn from(e: ConfigError) -> Self {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string())
    }
}

fn err(at: Option<String>, key: Option<String>, msg: impl Into<String>) -> ConfigError {
    ConfigError {
        at,
        key,
        msg: msg.into(),
    }
}

#[derive(Clone, Debug, Default)]
struct Origins(BTreeMap<String, String>);

#[derive(Debug)]
enum Value {
    Str(String),
    Int(u64),
    Bool(bool),
}

impl Config {
    /// Reads a config file's text on top of the defaults. `origin` names it
    /// in errors (`origin:line`). Does not validate ranges: call
    /// [`Config::validate`] once flags are applied too.
    pub fn parse(src: &str, origin: &str) -> Result<Config, ConfigError> {
        let mut cfg = Config::default();
        let src = src.strip_prefix('\u{feff}').unwrap_or(src);
        let mut section: Option<&str> = None;
        let mut seen_sections: Vec<&str> = Vec::new();
        let mut seen_keys: Vec<(String, usize)> = Vec::new();
        for (i, raw) in src.split('\n').enumerate() {
            let lineno = i + 1;
            let at = || Some(format!("{origin}:{lineno}"));
            let line = raw.strip_suffix('\r').unwrap_or(raw);
            if let Some(c) = line
                .chars()
                .find(|&c| (c.is_control() && c != '\t') || c == '\u{7f}')
            {
                return Err(err(
                    at(),
                    None,
                    format!("control character {:?} is not allowed", c),
                ));
            }
            let line = line.trim_matches([' ', '\t']);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                if rest.starts_with('[') {
                    return Err(err(
                        at(),
                        None,
                        "arrays of tables ([[...]]) are not supported",
                    ));
                }
                let close = rest
                    .find(']')
                    .ok_or_else(|| err(at(), None, "section header is missing its ']'"))?;
                let name = rest[..close].trim_matches([' ', '\t']);
                let after = rest[close + 1..].trim_matches([' ', '\t']);
                if !after.is_empty() && !after.starts_with('#') {
                    return Err(err(
                        at(),
                        None,
                        format!("unexpected {after:?} after the section header"),
                    ));
                }
                check_bare(name, "section name").map_err(|m| err(at(), None, m))?;
                let known = SECTIONS
                    .iter()
                    .copied()
                    .find(|s| *s == name)
                    .ok_or_else(|| {
                        err(
                            at(),
                            None,
                            format!(
                                "unknown section [{name}]; the sections are [{}]",
                                SECTIONS.join("], [")
                            ),
                        )
                    })?;
                if seen_sections.contains(&known) {
                    return Err(err(at(), None, format!("section [{name}] appears twice")));
                }
                seen_sections.push(known);
                section = Some(known);
                continue;
            }
            let eq = line.find('=').ok_or_else(|| {
                err(
                    at(),
                    None,
                    "expected `key = value`, a [section] header or a # comment",
                )
            })?;
            let name = line[..eq].trim_matches([' ', '\t']);
            check_bare(name, "key").map_err(|m| err(at(), None, m))?;
            let sec = section.ok_or_else(|| {
                err(
                    at(),
                    Some(name.into()),
                    "every key belongs in a section, e.g. [storage]",
                )
            })?;
            let full = format!("{sec}.{name}");
            let k = find_key(sec, name).ok_or_else(|| {
                let names: Vec<&str> = KEYS
                    .iter()
                    .filter(|k| k.section == sec)
                    .map(|k| k.name)
                    .collect();
                err(
                    at(),
                    Some(full.clone()),
                    format!("unknown key; [{sec}] has {}", names.join(", ")),
                )
            })?;
            if let Some((_, first)) = seen_keys.iter().find(|(f, _)| *f == full) {
                return Err(err(
                    at(),
                    Some(full),
                    format!("set twice (first on line {first})"),
                ));
            }
            seen_keys.push((full.clone(), lineno));
            let value = parse_value(line[eq + 1..].trim_matches([' ', '\t']))
                .map_err(|m| err(at(), Some(full.clone()), m))?;
            cfg.set(k, value)
                .map_err(|m| err(at(), Some(full.clone()), m))?;
            cfg.origins.0.insert(full, format!("{origin}:{lineno}"));
        }
        Ok(cfg)
    }

    /// Sets `section.key` from a command-line flag's text, the way the file
    /// would (sizes may carry a unit). `flag` names it in errors.
    pub fn set_flag(&mut self, name: &str, raw: &str, flag: &str) -> Result<(), ConfigError> {
        let k = name
            .split_once('.')
            .and_then(|(s, n)| find_key(s, n))
            .ok_or_else(|| err(Some(flag.into()), Some(name.into()), "unknown key"))?;
        let value = match k.kind {
            Kind::Count => Value::Int(
                parse_int(raw).map_err(|m| err(Some(flag.into()), Some(name.into()), m))?,
            ),
            Kind::Bool => match raw {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => {
                    return Err(err(
                        Some(flag.into()),
                        Some(name.into()),
                        "expected true or false",
                    ))
                }
            },
            _ => Value::Str(raw.into()),
        };
        self.set(k, value)
            .map_err(|m| err(Some(flag.into()), Some(name.into()), m))?;
        self.origins.0.insert(name.into(), flag.into());
        Ok(())
    }

    fn set(&mut self, k: &Key, v: Value) -> Result<(), String> {
        match (k.section, k.name) {
            ("storage", "dir") => self.storage.dir = string(v)?,
            ("storage", "memtable_size") => self.storage.memtable_size = size(v)?,
            ("compaction", "l0_trigger") => self.compaction.l0_trigger = count(v)?,
            ("compaction", "l0_stop") => self.compaction.l0_stop = count(v)?,
            ("compaction", "level_base") => self.compaction.level_base = size(v)?,
            ("compaction", "level_multiplier") => self.compaction.level_multiplier = count(v)?,
            ("compaction", "table_target") => self.compaction.table_target = size(v)?,
            ("compaction", "rate_limit_per_sec") => {
                self.compaction.rate_limit_per_sec = match v {
                    Value::Str(ref s) if s == "unlimited" => 0,
                    v => size(v)?,
                }
            }
            ("server", "listen") => self.server.listen = string(v)?,
            ("server", "allow_plaintext_remote") => {
                self.server.allow_plaintext_remote = match v {
                    Value::Bool(b) => b,
                    v => return Err(format!("expected true or false, found {}", describe(&v))),
                }
            }
            ("server", "users_file") => self.server.users_file = string(v)?,
            ("server", "max_unauthenticated") => self.server.max_unauthenticated = count(v)?,
            ("server", "max_unauthenticated_per_ip") => {
                self.server.max_unauthenticated_per_ip = count(v)?
            }
            ("server", "max_connections") => self.server.max_connections = count(v)?,
            ("server", "memory_budget") => self.server.memory_budget = size(v)?,
            ("server", "handshake_timeout") => self.server.handshake_timeout = duration(v)?,
            ("server", "idle_timeout") => self.server.idle_timeout = duration(v)?,
            ("server", "frame_timeout") => self.server.frame_timeout = duration(v)?,
            ("server", "write_timeout") => self.server.write_timeout = duration(v)?,
            ("log", "level") => self.log.level = level(v)?,
            ("log", "format") => self.log.format = format(v)?,
            _ => unreachable!("KEYS and Config::set disagree on {}.{}", k.section, k.name),
        }
        Ok(())
    }

    // the value as the file would spell it
    fn get(&self, k: &Key) -> String {
        match (k.section, k.name) {
            ("storage", "dir") => quote(&self.storage.dir),
            ("storage", "memtable_size") => render_size(self.storage.memtable_size),
            ("compaction", "l0_trigger") => self.compaction.l0_trigger.to_string(),
            ("compaction", "l0_stop") => self.compaction.l0_stop.to_string(),
            ("compaction", "level_base") => render_size(self.compaction.level_base),
            ("compaction", "level_multiplier") => self.compaction.level_multiplier.to_string(),
            ("compaction", "table_target") => render_size(self.compaction.table_target),
            ("compaction", "rate_limit_per_sec") => match self.compaction.rate_limit_per_sec {
                0 => quote("unlimited"),
                n => render_size(n),
            },
            ("server", "listen") => quote(&self.server.listen),
            ("server", "allow_plaintext_remote") => self.server.allow_plaintext_remote.to_string(),
            ("server", "users_file") => quote(&self.server.users_file),
            ("server", "max_unauthenticated") => self.server.max_unauthenticated.to_string(),
            ("server", "max_unauthenticated_per_ip") => {
                self.server.max_unauthenticated_per_ip.to_string()
            }
            ("server", "max_connections") => self.server.max_connections.to_string(),
            ("server", "memory_budget") => render_size(self.server.memory_budget),
            ("server", "handshake_timeout") => render_duration(self.server.handshake_timeout),
            ("server", "idle_timeout") => render_duration(self.server.idle_timeout),
            ("server", "frame_timeout") => render_duration(self.server.frame_timeout),
            ("server", "write_timeout") => render_duration(self.server.write_timeout),
            ("log", "level") => quote(self.log.level.as_str()),
            ("log", "format") => quote(self.log.format.as_str()),
            _ => unreachable!("KEYS and Config::get disagree on {}.{}", k.section, k.name),
        }
    }

    /// The whole configuration as a file [`Config::parse`] reads back to an
    /// equal `Config`, every key with its doc comment. What `--print-config`
    /// prints. (Secrets will never be inline here: #117 takes a file path.)
    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        for (i, sec) in SECTIONS.iter().enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(&format!("[{sec}]\n"));
            for k in KEYS.iter().filter(|k| k.section == *sec) {
                out.push_str(&format!("# {}\n{} = {}\n", k.doc, k.name, self.get(k)));
            }
        }
        out
    }

    /// Checks every range and cross-field rule. Run it after the file and
    /// the flags are applied, before opening anything.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let fail = |name: &str, msg: String| -> Result<(), ConfigError> {
            let k = name
                .split_once('.')
                .and_then(|(s, n)| find_key(s, n))
                .expect("validate names a real key");
            let at = self
                .origins
                .0
                .get(name)
                .cloned()
                .unwrap_or_else(|| "default".into());
            Err(err(
                Some(at),
                Some(format!("{name} = {}", self.get(k))),
                msg,
            ))
        };
        let range = |name: &str, v: u64, lo: u64, hi: u64, show: fn(u64) -> String| {
            if v < lo || v > hi {
                fail(
                    name,
                    format!("must be between {} and {}", show(lo), show(hi)),
                )
            } else {
                Ok(())
            }
        };
        let num = |n: u64| n.to_string();
        let sz = |n: u64| render_size(n).trim_matches('"').to_string();

        let s = &self.storage;
        if s.dir.is_empty() {
            fail("storage.dir", "must not be empty".into())?;
        }
        // the file can't hold them, so --print-config couldn't print them
        for (name, v) in [
            ("storage.dir", &s.dir),
            ("server.listen", &self.server.listen),
            ("server.users_file", &self.server.users_file),
        ] {
            if v.chars().any(|c| c.is_control() && c != '\t' && c != '\n') {
                fail(name, "must not contain control characters".into())?;
            }
        }
        range(
            "storage.memtable_size",
            s.memtable_size,
            64 * KIB,
            256 * MIB,
            sz,
        )?;

        let c = &self.compaction;
        range("compaction.l0_trigger", c.l0_trigger, 2, 64, num)?;
        if c.l0_stop <= c.l0_trigger {
            if self.blame_second("compaction.l0_stop", "compaction.l0_trigger") {
                fail(
                    "compaction.l0_trigger",
                    format!("must be less than compaction.l0_stop ({})", c.l0_stop),
                )?;
            }
            fail(
                "compaction.l0_stop",
                format!(
                    "must be greater than compaction.l0_trigger ({})",
                    c.l0_trigger
                ),
            )?;
        }
        range("compaction.l0_stop", c.l0_stop, 3, 256, num)?;
        range("compaction.level_base", c.level_base, MIB, TIB, sz)?;
        range(
            "compaction.level_multiplier",
            c.level_multiplier,
            2,
            100,
            num,
        )?;
        range("compaction.table_target", c.table_target, 64 * KIB, TIB, sz)?;
        if c.table_target > c.level_base {
            if self.blame_second("compaction.table_target", "compaction.level_base") {
                fail(
                    "compaction.level_base",
                    format!(
                        "must not be smaller than compaction.table_target ({})",
                        sz(c.table_target)
                    ),
                )?;
            }
            fail(
                "compaction.table_target",
                format!(
                    "must not be larger than compaction.level_base ({})",
                    sz(c.level_base)
                ),
            )?;
        }
        if c.rate_limit_per_sec != 0 && c.rate_limit_per_sec < 64 * KIB {
            fail(
                "compaction.rate_limit_per_sec",
                "must be \"unlimited\" or at least 64KiB (per second)".into(),
            )?;
        }

        let v = &self.server;
        match parse_listen(&v.listen) {
            None => fail(
                "server.listen",
                "must be IP:PORT (e.g. 127.0.0.1:7878 or [::1]:7878) or localhost:PORT".into(),
            )?,
            Some(addr) if !v.allow_plaintext_remote && !is_loopback_addr(&addr) => fail(
                "server.listen",
                "is not a loopback address; the server has no TLS, so set \
                 server.allow_plaintext_remote = true (--allow-plaintext-remote) to listen \
                 on it anyway (and set server.users_file, or anyone who reaches the port \
                 can read and write everything)"
                    .into(),
            )?,
            Some(_) => {}
        }
        range("server.max_connections", v.max_connections, 1, 8192, num)?;
        range(
            "server.max_unauthenticated",
            v.max_unauthenticated,
            1,
            8192,
            num,
        )?;
        range(
            "server.max_unauthenticated_per_ip",
            v.max_unauthenticated_per_ip,
            1,
            8192,
            num,
        )?;
        let min_budget = 2 * MAX_RESPONSE_FRAME as u64 + MIB;
        range(
            "server.memory_budget",
            v.memory_budget,
            min_budget,
            64 * GIB,
            sz,
        )?;
        if usize::try_from(v.memory_budget).is_err() {
            fail(
                "server.memory_budget",
                "does not fit this machine's address space".into(),
            )?;
        }
        for name in [
            "handshake_timeout",
            "idle_timeout",
            "frame_timeout",
            "write_timeout",
        ] {
            let d = match name {
                "handshake_timeout" => v.handshake_timeout,
                "idle_timeout" => v.idle_timeout,
                "frame_timeout" => v.frame_timeout,
                _ => v.write_timeout,
            };
            if d < Duration::from_secs(1) || d > Duration::from_secs(24 * 3600) {
                fail(
                    &format!("server.{name}"),
                    "must be between 1s and 24h".into(),
                )?;
            }
            if d.subsec_nanos() % 1_000_000 != 0 {
                fail(
                    &format!("server.{name}"),
                    "must be a whole number of milliseconds".into(),
                )?;
            }
        }
        Ok(())
    }

    // Of two keys that conflict, report the one that was set: true when
    // `first` came from the defaults and `second` didn't.
    fn blame_second(&self, first: &str, second: &str) -> bool {
        !self.origins.0.contains_key(first) && self.origins.0.contains_key(second)
    }

    /// The engine's settings. Only meaningful once [`Config::validate`]
    /// passed (every value then fits without clamping).
    pub(crate) fn lsm_options(&self) -> crate::lsm::Options {
        let c = &self.compaction;
        crate::lsm::Options {
            l0_trigger: c.l0_trigger as usize,
            level_base: c.level_base,
            level_multiplier: c.level_multiplier,
            table_target: c.table_target,
            l0_stop: c.l0_stop as usize,
            memtable_size: self.storage.memtable_size as usize,
        }
    }

    /// The users file named by `server.users_file`, loaded and checked;
    /// None when it is empty (no authentication).
    pub fn load_users(
        &self,
        env: &crate::env::EnvRef,
    ) -> std::io::Result<Option<std::sync::Arc<crate::users::UsersFile>>> {
        if self.server.users_file.is_empty() {
            return Ok(None);
        }
        let path = std::path::Path::new(&self.server.users_file);
        crate::users::UsersFile::load(env, path).map(|u| Some(std::sync::Arc::new(u)))
    }

    /// The server's settings, validating first. `users` is left empty: see
    /// [`Config::load_users`].
    pub fn server_config(&self) -> Result<ServerConfig, ConfigError> {
        self.validate()?;
        let v = &self.server;
        Ok(ServerConfig {
            listen: parse_listen(&v.listen).expect("validated"),
            allow_plaintext_remote: v.allow_plaintext_remote,
            users: None,
            max_unauthenticated: v.max_unauthenticated as usize,
            max_unauthenticated_per_ip: v.max_unauthenticated_per_ip as usize,
            max_connections: v.max_connections as usize,
            memory_budget: v.memory_budget as usize,
            handshake_timeout: v.handshake_timeout,
            idle_timeout: v.idle_timeout,
            frame_timeout: v.frame_timeout,
            write_timeout: v.write_timeout,
        })
    }

    /// One line per key, `section.key = default  # doc`, for `--help`.
    pub fn help() -> String {
        let d = Config::default();
        KEYS.iter()
            .map(|k| {
                format!(
                    "  {}.{} = {}\n      {}\n",
                    k.section,
                    k.name,
                    d.get(k),
                    k.doc
                )
            })
            .collect()
    }
}

/// `IP:PORT` (IPv6 in brackets) or `localhost:PORT`, which is 127.0.0.1.
/// No DNS: a name other than localhost is refused, so what the config says
/// is what gets bound.
pub fn parse_listen(s: &str) -> Option<SocketAddr> {
    if let Some(port) = s.strip_prefix("localhost:") {
        let port = port.parse::<u16>().ok()?;
        return Some(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    }
    s.parse().ok()
}

fn check_bare(name: &str, what: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err(format!("{what} is empty"));
    }
    if name.contains('.') {
        return Err(format!("dotted {what}s are not supported: {name:?}"));
    }
    if name.starts_with('"') || name.starts_with('\'') {
        return Err(format!("quoted {what}s are not supported: {name}"));
    }
    if let Some(c) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-'))
    {
        return Err(format!("{what} {name:?} contains {c:?}"));
    }
    Ok(())
}

// After a value only whitespace or a comment may follow.
fn rest_ok(rest: &str) -> Result<(), String> {
    let rest = rest.trim_matches([' ', '\t']);
    if rest.is_empty() || rest.starts_with('#') {
        Ok(())
    } else {
        Err(format!("unexpected {rest:?} after the value"))
    }
}

fn parse_value(s: &str) -> Result<Value, String> {
    if s.is_empty() || s.starts_with('#') {
        return Err("missing a value after '='".into());
    }
    if s.starts_with("\"\"\"") {
        return Err("multi-line strings are not supported".into());
    }
    if let Some(body) = s.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = body.char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    rest_ok(&body[i + 1..])?;
                    return Ok(Value::Str(out));
                }
                '\\' => match chars.next() {
                    Some((_, '"')) => out.push('"'),
                    Some((_, '\\')) => out.push('\\'),
                    Some((_, 'n')) => out.push('\n'),
                    Some((_, 't')) => out.push('\t'),
                    Some((_, e)) => {
                        return Err(format!(
                            "unsupported escape \\{e}; the escapes are \\\" \\\\ \\n \\t"
                        ))
                    }
                    None => break,
                },
                c => out.push(c),
            }
        }
        return Err("string is missing its closing '\"'".into());
    }
    if s.starts_with('\'') {
        return Err("single-quoted strings are not supported; use double quotes".into());
    }
    if s.starts_with('[') {
        return Err("arrays are not supported".into());
    }
    if s.starts_with('{') {
        return Err("inline tables are not supported".into());
    }
    let end = s.find([' ', '\t', '#']).unwrap_or(s.len());
    let (token, rest) = s.split_at(end);
    rest_ok(rest)?;
    match token {
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        _ => {}
    }
    if token.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '+') {
        return parse_int(token).map(Value::Int);
    }
    Err(format!(
        "expected a value: a \"string\", an integer, true or false; found {token:?}"
    ))
}

/// A non-negative decimal integer, TOML style: `_` only between digits, no
/// leading zeros, no sign, no hex.
fn parse_int(s: &str) -> Result<u64, String> {
    if s.starts_with('-') {
        return Err("must not be negative".into());
    }
    if s.starts_with('+') {
        return Err("write the number without a sign".into());
    }
    if s.len() > 1 && s.starts_with('0') {
        if s[1..].starts_with(['x', 'o', 'b']) {
            return Err("only decimal integers are supported".into());
        }
        return Err(format!("leading zeros are not allowed: {s}"));
    }
    if s.contains(['.', 'e', 'E'])
        && s.chars()
            .all(|c| c.is_ascii_digit() || "._eE+-".contains(c))
    {
        return Err("floats are not supported; use an integer".into());
    }
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return Err("expected an integer".into());
    }
    let mut n: u64 = 0;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'0'..=b'9' => {
                n = n
                    .checked_mul(10)
                    .and_then(|n| n.checked_add(u64::from(b - b'0')))
                    .ok_or_else(|| format!("{s} is too large"))?;
            }
            b'_' if i > 0
                && i + 1 < bytes.len()
                && bytes[i - 1].is_ascii_digit()
                && bytes[i + 1].is_ascii_digit() => {}
            b'_' => return Err(format!("'_' must sit between two digits: {s}")),
            _ => {
                return Err(format!(
                    "not an integer: {s:?} (a size or duration with a unit goes in quotes, \
                     e.g. \"4MiB\")"
                ))
            }
        }
    }
    Ok(n)
}

fn describe(v: &Value) -> String {
    match v {
        Value::Str(s) => format!("the string {s:?}"),
        Value::Int(n) => format!("the integer {n}"),
        Value::Bool(b) => format!("{b}"),
    }
}

fn string(v: Value) -> Result<String, String> {
    match v {
        Value::Str(s) => Ok(s),
        v => Err(format!("expected a \"string\", found {}", describe(&v))),
    }
}

fn level(v: Value) -> Result<Level, String> {
    let s = string(v)?;
    Level::parse(&s)
        .ok_or_else(|| format!("expected \"error\", \"warn\", \"info\" or \"debug\", found {s:?}"))
}

fn format(v: Value) -> Result<Format, String> {
    let s = string(v)?;
    Format::parse(&s).ok_or_else(|| format!("expected \"text\" or \"json\", found {s:?}"))
}

fn count(v: Value) -> Result<u64, String> {
    match v {
        Value::Int(n) => Ok(n),
        v => Err(format!("expected an integer, found {}", describe(&v))),
    }
}

// split "<digits><unit>" with optional space between
fn split_unit(s: &str) -> (&str, &str) {
    let end = s
        .find(|c: char| !(c.is_ascii_digit() || c == '_' || c == '-' || c == '+'))
        .unwrap_or(s.len());
    (&s[..end], s[end..].trim_start_matches(' '))
}

fn size(v: Value) -> Result<u64, String> {
    let s = match v {
        Value::Int(n) => return Ok(n),
        Value::Str(s) => s,
        v => {
            return Err(format!(
                "expected a size such as \"4MiB\" or a number of bytes, found {}",
                describe(&v)
            ))
        }
    };
    let (digits, unit) = split_unit(&s);
    let mult = match unit {
        "" | "B" => 1,
        "KiB" => KIB,
        "MiB" => MIB,
        "GiB" => GIB,
        "TiB" => TIB,
        "KB" | "kB" | "MB" | "GB" | "TB" | "K" | "M" | "G" | "k" => {
            return Err(format!(
                "unit {unit:?} is ambiguous; use KiB, MiB, GiB or TiB (powers of 1024)"
            ))
        }
        _ => {
            return Err(format!(
                "expected a size such as \"4MiB\" (units B, KiB, MiB, GiB, TiB), found {s:?}"
            ))
        }
    };
    parse_int(digits)?
        .checked_mul(mult)
        .ok_or_else(|| format!("{s} is too large"))
}

fn duration(v: Value) -> Result<Duration, String> {
    let s = match v {
        Value::Str(s) => s,
        Value::Int(n) => {
            return Err(format!(
                "a duration needs a unit: write \"{n}s\" (units ms, s, m, h)"
            ))
        }
        v => {
            return Err(format!(
                "expected a duration such as \"10s\", found {}",
                describe(&v)
            ))
        }
    };
    let (digits, unit) = split_unit(&s);
    let ms_per = match unit {
        "ms" => 1,
        "s" => 1000,
        "m" => 60 * 1000,
        "h" => 3600 * 1000,
        _ => {
            return Err(format!(
                "expected a duration such as \"10s\" (units ms, s, m, h), found {s:?}"
            ))
        }
    };
    let ms = parse_int(digits)?
        .checked_mul(ms_per)
        .ok_or_else(|| format!("{s} is too long"))?;
    Ok(Duration::from_millis(ms))
}

fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn render_size(n: u64) -> String {
    for (mult, unit) in [(TIB, "TiB"), (GIB, "GiB"), (MIB, "MiB"), (KIB, "KiB")] {
        if n >= mult && n.is_multiple_of(mult) {
            return format!("\"{}{unit}\"", n / mult);
        }
    }
    n.to_string()
}

fn render_duration(d: Duration) -> String {
    let ms = d.as_millis();
    for (per, unit) in [(3_600_000, "h"), (60_000, "m"), (1000, "s")] {
        if ms >= per && ms.is_multiple_of(per) {
            return format!("\"{}{unit}\"", ms / per);
        }
    }
    format!("\"{ms}ms\"")
}

#[cfg(test)]
mod tests;
