//! youdahedb-cli: talk to a running youdahedb-server (#21).
//!
//! ```text
//! youdahedb-cli [GLOBAL OPTIONS] [--] COMMAND [COMMAND OPTIONS] [--] ARGS...
//! youdahedb-cli [GLOBAL OPTIONS]            (interactive)
//! ```
//!
//! Built on `youdaheDB::client`. See `--help` for commands, output formats
//! and exit codes.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::time::Duration;

use youdaheDB::client::{Client, Error, FindCond, Options, Retry};
use youdaheDB::wire::{ErrorCode, MAX_VALUE_LEN};

const HELP: &str = "\
youdahedb-cli: a client for youdahedb-server

usage: youdahedb-cli [GLOBAL OPTIONS] [--] COMMAND [COMMAND OPTIONS] [--] ARGS...
       youdahedb-cli [GLOBAL OPTIONS]          (no command: interactive)

global options (before the command):
  --addr HOST:PORT      the server (127.0.0.1:7878, or $YOUDAHEDB_ADDR)
  --user NAME           log in with SCRAM-SHA-256; the password comes from
  --password-file PATH  the file's first line (chmod 600; `-` reads stdin),
                        or $YOUDAHEDB_PASSWORD. Never a flag: anyone can
                        read a command line with ps.
  --json                JSON output, one object per line
  --timeout DURATION    per try, e.g. 500ms, 2s (10s; at most 1 day).
                        Transient failures are tried up to 5 times in all,
                        so the worst case is several times this.
  --no-retry            fail on the first error
  -h, --help            this help
  --version

commands:
  get [--raw] KEY       print the value. --raw: exact bytes, no newline
  put KEY VALUE         VALUE `-` reads it from stdin (exact bytes: `echo`
                        adds a newline)
  delete KEY
  scan [--limit N] [START [END]]
                        rows with START <= key < END, one per line
  ping
  sql STATEMENT [PARAMS]    one SQL statement and optional JSON array

documents (#127; the server must speak protocol version 2):
  doc insert COLL ID JSON   add a JSON object; fails (exit 7) if ID exists
  doc get COLL ID           print it as JSON (bidi and invisible
                            characters as \\uXXXX escapes)
  doc replace COLL ID JSON  swap the whole document; it must exist
  doc upsert COLL ID JSON   write it whether or not it exists
  doc patch COLL ID PATCH   RFC 7396 merge patch (null removes a field);
                            prints the result
  doc delete COLL ID
  doc list [--limit N] COLL documents in id order, `ID<TAB>JSON` per line
  collections               every collection that has had a document
  doc find [--limit N] COLL PATH OP VALUE [OP VALUE]
                            documents whose field PATH (a.b.c) meets the
                            condition, via an index on it. OP is = > >= < <=
                            (or eq gt gte lt lte, no shell quoting needed);
                            two for a range. VALUE is JSON (36, true,
                            \"36\"); a bare word is a string: city = London
  index create COLL PATH    index a field; existing documents are added in
                            the background (index list shows progress)
  index drop COLL PATH
  index list COLL           PATH<TAB>STATE (building, ready, failed, dropping)
                        JSON or PATCH `-` reads it from stdin. COLL is 1-64
                        of A-Z a-z 0-9 _ -; ID is 1-512 bytes.

  `--` after the command ends its options: `get -- --odd-key`.

output: values are printed with control characters escaped (\\t \\n \\r \\e
\\\\ and \\u{..}), so a stored value can't move your terminal's cursor or
break the one-row-per-line format. Use --raw or --json for exact values.

exit codes:
  0  success
  1  get: the key has no value; doc get, replace, patch, delete: no such
     document
  2  usage: bad options or command, password file, value too large
  3  retry later: couldn't connect, timed out, connection lost, server busy
     or stopping (a put or delete that failed this way may have happened);
     doc find on an index still being built
  4  login failed, or the server needs a login
  5  the server refused the request
  6  protocol: the server sent something wrong, or couldn't prove it's
     the real server
  7  doc insert: a document with that id already exists;
     index create: that index exists

interactive: commands one per line; \"double quotes\" hold spaces and take
\\\" \\\\ \\n \\t \\r \\e \\xHH (00-7F) \\u{HEX}; 'single quotes' are literal.
help, quit; a line starting with # is a comment. On a terminal an error is printed and the session goes on;
with a script on stdin the first error stops it, with its exit code (141
if the output's reader went away). A missing key prints (nil) (nothing
with --raw) and is not an error. No line editing: try
`rlwrap youdahedb-cli`.
";

const OK: i32 = 0;
const NOT_FOUND: i32 = 1;
const USAGE: i32 = 2;
const RETRY_LATER: i32 = 3;
const AUTH: i32 = 4;
const SERVER: i32 = 5;
const PROTOCOL: i32 = 6;
const CONFLICT: i32 = 7;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let stdout = io::stdout();
    let mut out = Out {
        w: stdout.lock(),
        json: args_want_json(&args),
        script: false,
    };
    let code = match run(&args, &mut out) {
        Ok(code) => match out.w.flush() {
            // a full disk shows up here, not in the writes before it
            Ok(()) => code,
            Err(e) => out.io_exit(&e),
        },
        Err(Stop::Fail(f)) => {
            out.report(&f);
            let _ = out.w.flush();
            f.exit
        }
        Err(Stop::Io(e)) => out.io_exit(&e),
    };
    std::process::exit(code);
}

/// Exit code of a script whose output reader went away, like a shell's
/// for SIGPIPE: the rest of the script didn't run.
const BROKEN_PIPE: i32 = 141;

// --json is needed before parsing finishes, to report a usage error as JSON
fn args_want_json(args: &[String]) -> bool {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => return true,
            "--addr" | "--user" | "--password-file" | "--timeout" => {
                it.next();
            }
            a if a.starts_with('-') && a != "--" => {}
            _ => return false,
        }
    }
    false
}

/// Why a command stopped.
enum Stop {
    Fail(Fail),
    /// Writing the output failed.
    Io(io::Error),
}

impl From<io::Error> for Stop {
    fn from(e: io::Error) -> Stop {
        Stop::Io(e)
    }
}

impl From<Fail> for Stop {
    fn from(f: Fail) -> Stop {
        Stop::Fail(f)
    }
}

struct Fail {
    exit: i32,
    kind: &'static str,
    server_code: Option<u16>,
    message: String,
}

fn usage(message: impl Into<String>) -> Fail {
    Fail {
        exit: USAGE,
        kind: "usage",
        server_code: None,
        message: message.into(),
    }
}

fn classify(e: &Error) -> Fail {
    let server_code = e.code().map(|c| c.0);
    let (exit, kind) = match e {
        // one code for "try again later", whatever the cause
        _ if e.is_transient() => (
            RETRY_LATER,
            if server_code.is_some() {
                "server"
            } else {
                "network"
            },
        ),
        Error::Server { code, .. }
            if *code == ErrorCode::AUTH_FAILED || *code == ErrorCode::HANDSHAKE_REQUIRED =>
        {
            (AUTH, "auth")
        }
        Error::Server { code, .. } if *code == ErrorCode::UNSUPPORTED_VERSION => {
            (PROTOCOL, "protocol")
        }
        Error::Server { code, .. } if *code == ErrorCode::CONFLICT => (CONFLICT, "conflict"),
        Error::Server { code, .. } if *code == ErrorCode::INDEX_BUILDING => {
            (RETRY_LATER, "index_building")
        }
        Error::Server { code, .. } if *code == ErrorCode::NOT_FOUND => (NOT_FOUND, "not_found"),
        Error::Server { code, .. } if *code == ErrorCode::INVALID_DOCUMENT => {
            (SERVER, "invalid_document")
        }
        Error::Server { .. } => (SERVER, "server"),
        Error::Protocol(_) => (PROTOCOL, "protocol"),
        Error::InvalidInput(_) => (USAGE, "invalid_input"),
        Error::PoolExhausted => (RETRY_LATER, "network"),
        _ => (SERVER, "server"),
    };
    let message = match e {
        Error::Server { message, .. } => message.clone(),
        other => other.to_string(),
    };
    Fail {
        exit,
        kind,
        server_code,
        message,
    }
}

struct Out<W: Write> {
    w: W,
    json: bool,
    // reading commands from stdin: stopping early is a failure
    script: bool,
}

impl<W: Write> Out<W> {
    // stdout went away. One command into `| head` is fine; a script that
    // stops part-way is not. Any other write error (a full disk) is.
    fn io_exit(&self, e: &io::Error) -> i32 {
        if e.kind() == io::ErrorKind::BrokenPipe {
            return if self.script { BROKEN_PIPE } else { OK };
        }
        self.report(&Fail {
            exit: RETRY_LATER,
            kind: "output",
            server_code: None,
            message: format!("can't write the output: {e}"),
        });
        RETRY_LATER
    }

    fn report(&self, f: &Fail) {
        // stderr: a failed write there has nowhere to go
        if self.json {
            let code = f.server_code.map_or("null".to_string(), |c| c.to_string());
            eprintln!(
                "{{\"error\":{{\"kind\":\"{}\",\"exit\":{},\"server_code\":{code},\"message\":{}}}}}",
                f.kind,
                f.exit,
                json_str(&f.message)
            );
        } else {
            eprintln!("youdahedb-cli: {}", human(&f.message));
        }
    }
}

struct Global {
    addr: String,
    user: Option<String>,
    password_file: Option<String>,
    json: bool,
    timeout: Duration,
    retry: bool,
}

enum Cmd {
    Get {
        key: String,
        raw: bool,
    },
    Put {
        key: String,
        value: Value,
    },
    Delete {
        key: String,
    },
    Scan {
        start: Option<String>,
        end: Option<String>,
        limit: Option<u64>,
    },
    Ping,
    Sql(String, String),
    /// doc insert, replace, upsert or patch
    DocWrite {
        op: &'static str,
        coll: String,
        id: String,
        body: Value,
    },
    DocGet {
        coll: String,
        id: String,
    },
    DocDelete {
        coll: String,
        id: String,
    },
    DocList {
        coll: String,
        limit: Option<u64>,
    },
    Collections,
    DocFind {
        coll: String,
        path: String,
        cond: FindCond,
        limit: Option<u64>,
    },
    IndexCreate {
        coll: String,
        path: String,
    },
    IndexDrop {
        coll: String,
        path: String,
    },
    IndexList {
        coll: String,
    },
}

enum Value {
    Given(String),
    Stdin,
}

fn run<W: Write>(args: &[String], out: &mut Out<W>) -> Result<i32, Stop> {
    let (global, rest) = match parse_global(args)? {
        Parsed::Help => {
            out.w.write_all(HELP.as_bytes())?;
            return Ok(OK);
        }
        Parsed::Version => {
            writeln!(out.w, "youdahedb-cli {}", env!("CARGO_PKG_VERSION"))?;
            return Ok(OK);
        }
        Parsed::Run(g, rest) => (g, rest),
    };
    let cmd = match rest.is_empty() {
        true => None,
        false => Some(parse_cmd(&rest, false)?),
    };
    check_addr(&global.addr)?;
    let password = password(&global, cmd.as_ref())?;
    let mut opts = Options::new().io_timeout(global.timeout);
    if !global.retry {
        opts = opts.retry(Retry::none());
    }
    if let (Some(user), Some(pw)) = (&global.user, &password) {
        opts = opts.login(user, pw);
    }
    let mut client = Client::connect_with(global.addr.as_str(), opts).map_err(|e| classify(&e))?;
    match cmd {
        Some(cmd) => exec(&mut client, cmd, out, true),
        None => interactive(&mut client, out),
    }
}

enum Parsed {
    Help,
    Version,
    Run(Global, Vec<String>),
}

fn parse_global(args: &[String]) -> Result<Parsed, Fail> {
    let mut g = Global {
        addr: std::env::var("YOUDAHEDB_ADDR").unwrap_or_else(|_| "127.0.0.1:7878".into()),
        user: None,
        password_file: None,
        json: false,
        timeout: Duration::from_secs(10),
        retry: true,
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let mut value = |name: &str, allow_dash: bool| -> Result<String, Fail> {
            i += 1;
            match args.get(i) {
                Some(v) if allow_dash && v == "-" => Ok(v.clone()),
                Some(v) if !v.starts_with('-') => Ok(v.clone()),
                _ => Err(usage(format!("{name} needs a value"))),
            }
        };
        match a {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--version" => return Ok(Parsed::Version),
            "--addr" => g.addr = value("--addr", false)?,
            "--user" => g.user = Some(value("--user", false)?),
            "--password-file" => g.password_file = Some(value("--password-file", true)?),
            "--json" => g.json = true,
            "--no-retry" => g.retry = false,
            "--timeout" => {
                let v = value("--timeout", false)?;
                g.timeout = parse_duration(&v)
                    .ok_or_else(|| usage(format!("--timeout {v:?}: try 500ms, 2s or 1m")))?;
            }
            "--" => {
                i += 1;
                break;
            }
            a if a.starts_with('-') => {
                return Err(usage(format!(
                    "unknown option {a}; global options go before the command (see --help)"
                )))
            }
            _ => break,
        }
        i += 1;
    }
    if g.password_file.is_some() && g.user.is_none() {
        return Err(usage("--password-file needs --user"));
    }
    Ok(Parsed::Run(g, args[i..].to_vec()))
}

// HOST:PORT, or [IPv6]:PORT. Caught here, a typo is a usage error (2), not
// a network one (3) that automation would retry forever
fn check_addr(addr: &str) -> Result<(), Fail> {
    let ok = addr
        .rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p > 0));
    if ok {
        Ok(())
    } else {
        Err(usage(format!(
            "--addr {addr:?}: expected HOST:PORT, e.g. 127.0.0.1:7878"
        )))
    }
}

fn parse_duration(s: &str) -> Option<Duration> {
    let (n, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: u64 = n.parse().ok()?;
    let d = match unit {
        "ms" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.checked_mul(60)?),
        _ => return None,
    };
    // a day is already far past any useful wait
    (!d.is_zero() && d <= Duration::from_secs(86_400)).then_some(d)
}

/// `COMMAND [COMMAND OPTIONS] [--] ARGS...`. Arguments may start with `-`
/// (`put counter -1`); only option values are checked.
fn parse_cmd(words: &[String], interactive: bool) -> Result<Cmd, Fail> {
    if words[0] == "sql" {
        if !(2..=3).contains(&words.len()) {
            return Err(usage("sql STATEMENT [JSON_PARAMS]"));
        }
        return Ok(Cmd::Sql(
            words[1].clone(),
            words.get(2).cloned().unwrap_or_else(|| "[]".into()),
        ));
    }
    if words[0] == "doc" {
        return parse_doc(&words[1..], interactive);
    }
    if words[0] == "index" {
        return parse_index(&words[1..]);
    }
    let name = words[0].as_str();
    let mut raw = false;
    let mut limit = None;
    let mut i = 1;
    while i < words.len() {
        match (name, words[i].as_str()) {
            (_, "--") => {
                i += 1;
                break;
            }
            ("get", "--raw") => raw = true,
            ("scan", "--limit") => {
                i += 1;
                let v = words.get(i).map(String::as_str).unwrap_or("");
                limit = Some(v.parse::<u64>().ok().filter(|&n| n > 0).ok_or_else(|| {
                    usage(format!("--limit needs a count of 1 or more, got {v:?}"))
                })?);
            }
            (_, o) if o.starts_with("--") => {
                return Err(usage(format!(
                    "{name}: unknown option {o} (use -- before an argument that starts with --)"
                )))
            }
            _ => break,
        }
        i += 1;
    }
    let pos = &words[i..];
    let want = |n: std::ops::RangeInclusive<usize>, shape: &str| -> Result<(), Fail> {
        if n.contains(&pos.len()) {
            Ok(())
        } else {
            Err(usage(format!("usage: {name} {shape}")))
        }
    };
    Ok(match name {
        "get" => {
            want(1..=1, "[--raw] KEY")?;
            Cmd::Get {
                key: pos[0].clone(),
                raw,
            }
        }
        "put" => {
            want(2..=2, "KEY VALUE")?;
            let value = if pos[1] == "-" {
                if interactive {
                    return Err(usage(
                        "put KEY - reads stdin, which is the script here; give the value",
                    ));
                }
                Value::Stdin
            } else {
                Value::Given(pos[1].clone())
            };
            Cmd::Put {
                key: pos[0].clone(),
                value,
            }
        }
        "delete" => {
            want(1..=1, "KEY")?;
            Cmd::Delete {
                key: pos[0].clone(),
            }
        }
        "scan" => {
            want(0..=2, "[--limit N] [START [END]]")?;
            Cmd::Scan {
                start: pos.first().cloned(),
                end: pos.get(1).cloned(),
                limit,
            }
        }
        "ping" => {
            want(0..=0, "")?;
            Cmd::Ping
        }
        "collections" => {
            want(0..=0, "")?;
            Cmd::Collections
        }
        other => return Err(usage(format!("unknown command {other:?} (see --help)"))),
    })
}

fn parse_doc(words: &[String], interactive: bool) -> Result<Cmd, Fail> {
    const SUBS: &str = "insert, get, replace, upsert, patch, delete, list or find";
    let Some(sub) = words.first() else {
        return Err(usage(format!("usage: doc {{{SUBS}}} ...")));
    };
    let mut limit = None;
    let mut i = 1;
    while i < words.len() {
        match (sub.as_str(), words[i].as_str()) {
            (_, "--") => {
                i += 1;
                break;
            }
            ("list" | "find", "--limit") => {
                i += 1;
                let v = words.get(i).map(String::as_str).unwrap_or("");
                limit = Some(v.parse::<u64>().ok().filter(|&n| n > 0).ok_or_else(|| {
                    usage(format!("--limit needs a count of 1 or more, got {v:?}"))
                })?);
            }
            (_, o) if o.starts_with("--") => {
                return Err(usage(format!(
                    "doc {sub}: unknown option {o} (use -- before an argument that starts with --)"
                )))
            }
            _ => break,
        }
        i += 1;
    }
    let pos = &words[i..];
    let want = |n: usize, shape: &str| -> Result<(), Fail> {
        if pos.len() == n {
            Ok(())
        } else {
            Err(usage(format!("usage: doc {sub} {shape}")))
        }
    };
    Ok(match sub.as_str() {
        "insert" | "replace" | "upsert" | "patch" => {
            let op = match sub.as_str() {
                "insert" => "insert",
                "replace" => "replace",
                "upsert" => "upsert",
                _ => "patch",
            };
            want(
                3,
                if op == "patch" {
                    "COLL ID PATCH"
                } else {
                    "COLL ID JSON"
                },
            )?;
            let body = if pos[2] == "-" {
                if interactive {
                    return Err(usage(
                        "`-` reads stdin, which is the script here; give the JSON",
                    ));
                }
                Value::Stdin
            } else {
                Value::Given(pos[2].clone())
            };
            Cmd::DocWrite {
                op,
                coll: pos[0].clone(),
                id: pos[1].clone(),
                body,
            }
        }
        "get" | "delete" => {
            want(2, "COLL ID")?;
            let (coll, id) = (pos[0].clone(), pos[1].clone());
            if sub == "get" {
                Cmd::DocGet { coll, id }
            } else {
                Cmd::DocDelete { coll, id }
            }
        }
        "find" => {
            const SHAPE: &str = "[--limit N] COLL PATH OP VALUE [OP VALUE]";
            if pos.len() != 4 && pos.len() != 6 {
                return Err(usage(format!("usage: doc find {SHAPE}")));
            }
            let mut cond: Option<FindCond> = None;
            for pair in pos[2..].chunks(2) {
                let (op, v) = (pair[0].as_str(), find_value(&pair[1]));
                let (lower, upper) = match op {
                    "=" | "eq" => {
                        if cond.is_some() {
                            return Err(usage("doc find: = can't be combined"));
                        }
                        cond = Some(FindCond::Eq(v));
                        continue;
                    }
                    ">" | "gt" => (Some((v, false)), None),
                    ">=" | "gte" => (Some((v, true)), None),
                    "<" | "lt" => (None, Some((v, false))),
                    "<=" | "lte" => (None, Some((v, true))),
                    other => {
                        return Err(usage(format!(
                            "doc find: unknown operator {other:?}; use = > >= < <= (or eq gt gte lt lte)"
                        )))
                    }
                };
                cond = Some(match cond {
                    None => FindCond::Range { lower, upper },
                    Some(FindCond::Range {
                        lower: l0,
                        upper: u0,
                    }) if (l0.is_none() || lower.is_none())
                        && (u0.is_none() || upper.is_none()) =>
                    {
                        FindCond::Range {
                            lower: l0.or(lower),
                            upper: u0.or(upper),
                        }
                    }
                    _ => {
                        return Err(usage(
                            "doc find: give one lower and one upper bound, or one =",
                        ))
                    }
                });
            }
            Cmd::DocFind {
                coll: pos[0].clone(),
                path: pos[1].clone(),
                cond: cond.expect("at least one pair"),
                limit,
            }
        }
        "list" => {
            want(1, "[--limit N] COLL")?;
            Cmd::DocList {
                coll: pos[0].clone(),
                limit,
            }
        }
        other => return Err(usage(format!("doc {other:?}: use {SUBS}"))),
    })
}

// A find value: JSON if it parses as one, else a bare word as a string
fn find_value(w: &str) -> String {
    match youdaheDB::json::parse(w, youdaheDB::json::Limits::default()) {
        Ok(_) => w.to_string(),
        Err(_) => youdaheDB::json::Value::String(w.to_string()).to_json(),
    }
}

fn parse_index(words: &[String]) -> Result<Cmd, Fail> {
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let words = match words.iter().position(|w| *w == "--") {
        Some(i) => [&words[..i], &words[i + 1..]].concat(),
        None => words,
    };
    Ok(match words.as_slice() {
        ["create", coll, path] => Cmd::IndexCreate {
            coll: coll.to_string(),
            path: path.to_string(),
        },
        ["drop", coll, path] => Cmd::IndexDrop {
            coll: coll.to_string(),
            path: path.to_string(),
        },
        ["list", coll] => Cmd::IndexList {
            coll: coll.to_string(),
        },
        _ => {
            return Err(usage(
                "usage: index create COLL PATH | index drop COLL PATH | index list COLL",
            ))
        }
    })
}

// The server's JSON, checked before it's printed: in --json output it's
// embedded as is, so it must be one valid value
fn checked_json(text: String) -> Result<String, Fail> {
    match youdaheDB::json::parse(&text, youdaheDB::json::Limits::default()) {
        Ok(v) => Ok(safe_json(&v.to_json())),
        Err(e) => Err(Fail {
            exit: PROTOCOL,
            kind: "protocol",
            server_code: None,
            message: format!("the server sent a document that isn't JSON: {e}"),
        }),
    }
}

fn not_found() -> Fail {
    Fail {
        exit: NOT_FOUND,
        kind: "not_found",
        server_code: None,
        message: "no document with that id".into(),
    }
}

fn password(g: &Global, cmd: Option<&Cmd>) -> Result<Option<String>, Fail> {
    let Some(_) = &g.user else { return Ok(None) };
    let line = match g.password_file.as_deref() {
        Some("-") => {
            if matches!(
                cmd,
                Some(
                    Cmd::Put {
                        value: Value::Stdin,
                        ..
                    } | Cmd::DocWrite {
                        body: Value::Stdin,
                        ..
                    }
                )
            ) || cmd.is_none()
            {
                return Err(usage(
                    "--password-file - reads stdin, which this command needs for something else",
                ));
            }
            let mut line = Vec::new();
            io::stdin()
                .lock()
                .take(64 * 1024)
                .read_until(b'\n', &mut line)
                .map_err(|e| usage(format!("can't read the password from stdin: {e}")))?;
            first_line(line, "stdin")?
        }
        Some(path) => read_password_file(path)?,
        None => std::env::var("YOUDAHEDB_PASSWORD").map_err(|_| {
            usage("--user needs a password: --password-file PATH, or $YOUDAHEDB_PASSWORD")
        })?,
    };
    let pw = line.lines().next().unwrap_or("").to_string();
    if pw.is_empty() {
        return Err(usage("the password is empty"));
    }
    Ok(Some(pw))
}

// Only a regular file: opening a FIFO would block forever. Checked before
// opening (so nothing blocks) and again on the open file (so what's checked
// is what's read).
fn read_password_file(path: &str) -> Result<String, Fail> {
    let err = |e: io::Error| usage(format!("{path}: {e}"));
    let before = std::fs::metadata(path).map_err(err)?;
    if !before.is_file() {
        return Err(usage(format!("{path} is not a regular file")));
    }
    let f = std::fs::File::open(path).map_err(err)?;
    let meta = f.metadata().map_err(err)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if (meta.dev(), meta.ino()) != (before.dev(), before.ino()) {
            return Err(usage(format!("{path} changed while being opened")));
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(usage(format!(
                "{path} is readable by other users; run `chmod 600 {path}`"
            )));
        }
    }
    if !meta.is_file() {
        return Err(usage(format!("{path} is not a regular file")));
    }
    let mut first = Vec::new();
    io::BufReader::new(f.take(64 * 1024))
        .read_until(b'\n', &mut first)
        .map_err(err)?;
    first_line(first, path)
}

// only the first line has to be text: what follows it doesn't matter
fn first_line(mut bytes: Vec<u8>, from: &str) -> Result<String, Fail> {
    if let Some(n) = bytes.iter().position(|&b| b == b'\n') {
        bytes.truncate(n);
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    String::from_utf8(bytes).map_err(|_| usage(format!("the password in {from} is not UTF-8")))
}

/// Runs one command. `Ok(NOT_FOUND)` for a missing key in one-shot mode.
fn exec<W: Write>(c: &mut Client, cmd: Cmd, out: &mut Out<W>, one_shot: bool) -> Result<i32, Stop> {
    let fail = |e: Error| Stop::Fail(classify(&e));
    match cmd {
        Cmd::Get { key, raw } => {
            let v = c.get(&key).map_err(fail)?;
            match (&v, out.json, raw) {
                (_, true, _) => writeln!(
                    out.w,
                    "{{\"key\":{},\"value\":{}}}",
                    json_str(&key),
                    v.as_deref().map_or("null".into(), json_str)
                )?,
                (Some(v), false, true) => out.w.write_all(v.as_bytes())?,
                (Some(v), false, false) => writeln!(out.w, "{}", human(v))?,
                (None, false, false) if !one_shot => writeln!(out.w, "(nil)")?,
                (None, false, _) => {}
            }
            Ok(if v.is_none() && one_shot {
                NOT_FOUND
            } else {
                OK
            })
        }
        Cmd::Put { key, value } => {
            let value = match value {
                Value::Given(v) => v,
                Value::Stdin => read_value()?,
            };
            c.put(&key, &value).map_err(fail)?;
            ok(out)
        }
        Cmd::Delete { key } => {
            c.delete(&key).map_err(fail)?;
            ok(out)
        }
        Cmd::Sql(text, params) => {
            let result = c.sql(&text, &params).map_err(fail)?;
            writeln!(out.w, "{}", safe_json(&result))?;
            Ok(OK)
        }
        Cmd::Ping => {
            c.ping().map_err(fail)?;
            if out.json {
                writeln!(out.w, "{{\"ok\":true}}")?;
            } else {
                writeln!(out.w, "PONG")?;
            }
            Ok(OK)
        }
        Cmd::DocWrite { op, coll, id, body } => {
            let body = match body {
                Value::Given(v) => v,
                Value::Stdin => read_value()?,
            };
            match op {
                "insert" => c.insert(&coll, &id, &body).map_err(fail)?,
                "replace" => c.replace(&coll, &id, &body).map_err(fail)?,
                "upsert" => c.upsert(&coll, &id, &body).map_err(fail)?,
                _ => {
                    let doc = checked_json(c.patch(&coll, &id, &body).map_err(fail)?)?;
                    print_doc(out, &coll, &id, &doc)?;
                    return Ok(OK);
                }
            }
            ok(out)
        }
        Cmd::DocGet { coll, id } => match c.get_doc(&coll, &id).map_err(fail)? {
            Some(doc) => {
                print_doc(out, &coll, &id, &checked_json(doc)?)?;
                Ok(OK)
            }
            None if one_shot => Err(not_found().into()),
            None => {
                if out.json {
                    writeln!(
                        out.w,
                        "{{\"collection\":{},\"id\":{},\"doc\":null}}",
                        json_str(&coll),
                        json_str(&id)
                    )?;
                } else {
                    writeln!(out.w, "(nil)")?;
                }
                Ok(OK)
            }
        },
        Cmd::DocDelete { coll, id } => {
            if c.delete_doc(&coll, &id).map_err(fail)? {
                ok(out)
            } else {
                Err(not_found().into())
            }
        }
        Cmd::DocList { coll, limit } => {
            for row in c.docs(&coll).take(limit.map_or(usize::MAX, |n| n as usize)) {
                let (id, doc) = row.map_err(fail)?;
                let doc = checked_json(doc)?;
                if out.json {
                    writeln!(out.w, "{{\"id\":{},\"doc\":{doc}}}", json_str(&id))?;
                } else {
                    writeln!(out.w, "{}\t{doc}", human(&id))?;
                }
            }
            Ok(OK)
        }
        Cmd::DocFind {
            coll,
            path,
            cond,
            limit,
        } => {
            for row in c
                .find(&coll, &path, cond)
                .take(limit.map_or(usize::MAX, |n| n as usize))
            {
                let (id, doc) = row.map_err(fail)?;
                let doc = checked_json(doc)?;
                if out.json {
                    writeln!(out.w, "{{\"id\":{},\"doc\":{doc}}}", json_str(&id))?;
                } else {
                    writeln!(out.w, "{}\t{doc}", human(&id))?;
                }
            }
            Ok(OK)
        }
        Cmd::IndexCreate { coll, path } => {
            c.create_index(&coll, &path).map_err(fail)?;
            ok(out)
        }
        Cmd::IndexDrop { coll, path } => {
            c.drop_index(&coll, &path).map_err(fail)?;
            ok(out)
        }
        Cmd::IndexList { coll } => {
            for (path, state) in c.indexes(&coll).map_err(fail)? {
                let state = checked_json(state)?;
                if out.json {
                    writeln!(out.w, "{{\"path\":{},\"index\":{state}}}", json_str(&path))?;
                } else {
                    let v = youdaheDB::json::parse(&state, youdaheDB::json::Limits::default())
                        .expect("checked");
                    let field = |k: &str| match v.get(k) {
                        Some(youdaheDB::json::Value::String(s)) => human(s).into_owned(),
                        _ => String::new(),
                    };
                    let reason = field("reason");
                    if reason.is_empty() {
                        writeln!(out.w, "{}\t{}", human(&path), field("state"))?;
                    } else {
                        writeln!(out.w, "{}\t{}\t{reason}", human(&path), field("state"))?;
                    }
                }
            }
            Ok(OK)
        }
        Cmd::Collections => {
            for name in c.collections().map_err(fail)? {
                if out.json {
                    writeln!(out.w, "{{\"collection\":{}}}", json_str(&name))?;
                } else {
                    writeln!(out.w, "{}", human(&name))?;
                }
            }
            Ok(OK)
        }
        Cmd::Scan { start, end, limit } => {
            let page = limit.map_or(u32::MAX, |n| n.min(u32::MAX as u64) as u32);
            let rows: Box<dyn Iterator<Item = _>> = match (start.as_deref(), end.as_deref()) {
                (None, _) => Box::new(c.scan(..).page_size(page)),
                (Some(s), None) => Box::new(c.scan(s..).page_size(page)),
                (Some(s), Some(e)) => Box::new(c.scan(s..e).page_size(page)),
            };
            for row in rows.take(limit.map_or(usize::MAX, |n| n as usize)) {
                let (k, v) = row.map_err(fail)?;
                if out.json {
                    writeln!(
                        out.w,
                        "{{\"key\":{},\"value\":{}}}",
                        json_str(&k),
                        json_str(&v)
                    )?;
                } else {
                    writeln!(out.w, "{}\t{}", human(&k), human(&v))?;
                }
            }
            Ok(OK)
        }
    }
}

fn print_doc<W: Write>(out: &mut Out<W>, coll: &str, id: &str, doc: &str) -> io::Result<()> {
    if out.json {
        writeln!(
            out.w,
            "{{\"collection\":{},\"id\":{},\"doc\":{doc}}}",
            json_str(coll),
            json_str(id)
        )
    } else {
        writeln!(out.w, "{doc}")
    }
}

fn ok<W: Write>(out: &mut Out<W>) -> Result<i32, Stop> {
    if out.json {
        writeln!(out.w, "{{\"ok\":true}}")?;
    } else {
        writeln!(out.w, "OK")?;
    }
    Ok(OK)
}

fn read_value() -> Result<String, Fail> {
    let mut buf = Vec::new();
    io::stdin()
        .lock()
        .take(MAX_VALUE_LEN as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| usage(format!("can't read the value from stdin: {e}")))?;
    if buf.len() > MAX_VALUE_LEN {
        return Err(usage(format!(
            "the value on stdin is over the limit of {MAX_VALUE_LEN} bytes"
        )));
    }
    String::from_utf8(buf).map_err(|_| usage("the value on stdin is not UTF-8"))
}

fn interactive<W: Write>(c: &mut Client, out: &mut Out<W>) -> Result<i32, Stop> {
    let stdin = io::stdin();
    let tty = stdin.is_terminal();
    out.script = true;
    let mut line = String::new();
    loop {
        if tty {
            eprint!("ydb> ");
            let _ = io::stderr().flush();
        }
        line.clear();
        if stdin
            .lock()
            .read_line(&mut line)
            .map_err(|e| Stop::Fail(usage(format!("can't read stdin: {e}"))))?
            == 0
        {
            return Ok(OK);
        }
        let words = match split_line(line.trim_end_matches(['\n', '\r'])) {
            Ok(w) => w,
            Err(f) if tty => {
                out.report(&f);
                continue;
            }
            Err(f) => return Err(Stop::Fail(f)),
        };
        match words.first().map(String::as_str) {
            None => {}
            Some("quit" | "exit") => return Ok(OK),
            // stdout stays one JSON object per line
            Some("help") if out.json => eprint!("{HELP}"),
            Some("help") => out.w.write_all(HELP.as_bytes())?,
            Some(w) if w.starts_with('#') => {}
            Some(_) => {
                let done = parse_cmd(&words, true)
                    .map_err(Stop::Fail)
                    .and_then(|cmd| exec(c, cmd, out, false));
                match done {
                    Ok(_) => {}
                    Err(Stop::Fail(f)) if tty => out.report(&f),
                    Err(e) => return Err(e),
                }
            }
        }
        // a script's output appears as it goes
        out.w.flush()?;
    }
}

/// Splits an interactive line into words. `"..."` holds spaces and takes
/// escapes; `'...'` is literal. Quotes next to text join it, as in a shell.
fn split_line(line: &str) -> Result<Vec<String>, Fail> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err(usage("unclosed '")),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => word.push(unescape(&mut chars)?),
                        Some(c) => word.push(c),
                        None => return Err(usage("unclosed \"")),
                    }
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    Ok(words)
}

fn unescape(chars: &mut std::str::Chars<'_>) -> Result<char, Fail> {
    Ok(match chars.next() {
        Some('"') => '"',
        Some('\\') => '\\',
        Some('n') => '\n',
        Some('t') => '\t',
        Some('r') => '\r',
        Some('e') => '\x1b',
        Some('x') => {
            let hex: String = chars.by_ref().take(2).collect();
            let digits = hex.len() == 2 && hex.chars().all(|c| c.is_ascii_hexdigit());
            u8::from_str_radix(&hex, 16)
                .ok()
                .filter(|b| digits && b.is_ascii())
                .map(char::from)
                .ok_or_else(|| usage(format!("\\x{hex}: \\xHH takes 00-7F; use \\u{{..}} above")))?
        }
        Some('u') => {
            let mut hex = String::new();
            let ok = chars.next() == Some('{')
                && loop {
                    match chars.next() {
                        Some('}') => break true,
                        Some(c) if c.is_ascii_hexdigit() && hex.len() < 6 => hex.push(c),
                        _ => break false,
                    }
                };
            u32::from_str_radix(&hex, 16)
                .ok()
                .filter(|_| ok)
                .and_then(char::from_u32)
                .ok_or_else(|| usage("\\u takes {HEX}, a Unicode scalar value"))?
        }
        other => {
            return Err(usage(format!(
                "unknown escape \\{}",
                other.map_or(String::new(), String::from)
            )))
        }
    })
}

// characters a terminal acts on, or that reorder text on screen
fn needs_escape(c: char) -> bool {
    c == '\\'
        || c.is_control()
        || matches!(
            c,
            // bidi marks, overrides and isolates
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            // zero-width and invisible: `admin\u{200b}` must not look like `admin`
            | '\u{200B}'..='\u{200D}' | '\u{2060}'..='\u{2064}' | '\u{FEFF}' | '\u{00AD}'
            // line and paragraph separators
            | '\u{2028}' | '\u{2029}'
        )
}

/// Normalized JSON with the characters [`needs_escape`] flags (outside
/// the backslash, which JSON already escapes) written as `\uXXXX`: still
/// the same JSON, and safe on a terminal. Normalized JSON has non-ASCII
/// only inside strings, and every flagged character is in the BMP.
fn safe_json(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if c != '\\' && needs_escape(c) {
            let _ = write!(o, "\\u{:04x}", c as u32);
        } else {
            o.push(c);
        }
    }
    o
}

/// For people: control and bidi characters escaped.
fn human(s: &str) -> Cow<'_, str> {
    if !s.chars().any(needs_escape) {
        return Cow::Borrowed(s);
    }
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '\t' => o.push_str("\\t"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\x1b' => o.push_str("\\e"),
            c if needs_escape(c) => {
                let _ = write!(o, "\\u{{{:x}}}", c as u32);
            }
            c => o.push(c),
        }
    }
    Cow::Owned(o)
}

/// A JSON string literal.
fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            // controls (C1 too), bidi and invisible characters: escaped,
            // so a --json line can't rewrite the terminal either
            c if needs_escape(c) => {
                let _ = write!(o, "\\u{:04x}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}
