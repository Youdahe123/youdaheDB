//! youdahedb-server: serves one data directory over TCP (#19).
//!
//! ```text
//! youdahedb-server [--config FILE] [--print-config] [FLAGS]
//! ```
//!
//! Settings come from the defaults, then `--config FILE`, then flags, which
//! win whatever their order (#22). Everything is validated before the data
//! directory is opened or the port bound: a bad setting exits 2 with the
//! file and line (or flag) it came from. `--print-config` prints the
//! effective configuration as a config file and exits.
//!
//! Runs until killed. Every acknowledged write is in the WAL, so killing it
//! loses nothing that was acknowledged.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::io::Read;

// stderr may be closed (a dead log pipe): a warning that can't be written
// is dropped, never a reason to die
macro_rules! eprintln {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($t)*);
    }};
}
use std::path::Path;

use youdaheDB::backup;
use youdaheDB::config::{Config, MAX_CONFIG_FILE};
use youdaheDB::env::{std_env, EnvRef};
use youdaheDB::server::{is_loopback_addr, Server};
use youdaheDB::users::{UsersFile, DEFAULT_ITERATIONS};
use youdaheDB::Engine;

const USAGE: &str =
    "usage: youdahedb-server [--version] [--config FILE] [--print-config] [--dir PATH] \
[--listen IP:PORT] [--max-connections N] [--memory-budget SIZE] [--memtable-size SIZE] \
[--compaction-rate SIZE|unlimited] [--allow-plaintext-remote] [--users-file PATH] \
[--log-level LEVEL]
       youdahedb-server --users-file PATH --add-user NAME [--read-only] [--iterations N]   (password on stdin)
       youdahedb-server --users-file PATH --remove-user NAME
       youdahedb-server --dir PATH --backup BACKUP     (with the server stopped)
       youdahedb-server --dir PATH --restore BACKUP    (PATH must be missing or empty)
       youdahedb-server --check-backup BACKUP";

// flag -> config key; each takes a value
const FLAGS: &[(&str, &str)] = &[
    ("--dir", "storage.dir"),
    ("--listen", "server.listen"),
    ("--max-connections", "server.max_connections"),
    ("--memory-budget", "server.memory_budget"),
    ("--memtable-size", "storage.memtable_size"),
    ("--compaction-rate", "compaction.rate_limit_per_sec"),
    ("--users-file", "server.users_file"),
    ("--log-level", "log.level"),
];

enum UserAction {
    /// The name, and whether the user is read-only (#129).
    Add(String, bool),
    Remove(String),
}

// --add-user / --remove-user: change the users file and exit
fn edit_users(env: &EnvRef, cfg: &Config, action: UserAction, iterations: Option<u32>) {
    let path_str = cfg.server.users_file.clone();
    if path_str.is_empty() {
        usage_fail("--add-user and --remove-user need --users-file (or server.users_file)");
    }
    let path = Path::new(&path_str);
    // one edit at a time: another --add-user / --remove-user waits, so
    // neither saves over the other's change
    let _lock = UsersFile::lock_for_edit(env, path)
        .unwrap_or_else(|e| fail_io(&format!("can't lock {path_str} for editing: {e}")));
    let existing = env.exists(path);
    let mut users = if existing {
        UsersFile::load(env, path).unwrap_or_else(|e| fail(&e.to_string()))
    } else {
        UsersFile::new(env, iterations.unwrap_or(DEFAULT_ITERATIONS))
            .unwrap_or_else(|e| fail(&e.to_string()))
    };
    if let Some(n) = iterations {
        if existing && n != users.iterations() {
            fail(&format!(
                "{path_str} uses {} iterations and every user shares one count; \
                 --iterations only applies to a new file",
                users.iterations()
            ));
        }
    }
    let done = match action {
        UserAction::Add(name, readonly) => {
            // std can't turn terminal echo off: pipe it in, e.g.
            // `read -rs P && printf '%s\n' "$P" | youdahedb-server ... --add-user alice`
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .unwrap_or_else(|e| fail_io(&format!("can't read the password from stdin: {e}")));
            let password = line.trim_end_matches(['\n', '\r']);
            if password.is_empty() {
                fail("--add-user reads the password from the first line of stdin; it was empty");
            }
            let verb = if users.contains(&name) {
                "updated"
            } else {
                "added"
            };
            users
                .set_password(env, &name, password)
                .unwrap_or_else(|e| fail(&e.to_string()));
            users.set_readonly(&name, readonly);
            let access = if readonly { "read-only" } else { "read-write" };
            format!("{verb} user {name} ({access})")
        }
        UserAction::Remove(name) => {
            if !users.remove(&name) {
                fail(&format!("{path_str} has no user {name}"));
            }
            format!("removed user {name}")
        }
    };
    users
        .save(env, path)
        .unwrap_or_else(|e| fail_io(&format!("can't write {path_str}: {e}")));
    println!("youdahedb-server: {done} in {path_str}");
}

enum BackupAction {
    Write(String),
    Check(String),
    Restore(String),
}

// --backup / --check-backup / --restore (#48): do it and exit
fn run_backup(env: &EnvRef, cfg: &Config, action: BackupAction) {
    let dir = &cfg.storage.dir;
    let (info, done) = match &action {
        BackupAction::Write(to) => {
            // opening makes a missing database, so a typo in --dir would
            // end in a perfectly good backup of nothing
            if !env.exists(&Path::new(dir).join("MANIFEST")) {
                fail(&format!("no database in {dir}"));
            }
            let engine = Engine::open_with_config(env, cfg)
                .unwrap_or_else(|e| fail_io(&format!("can't open {dir}: {e}")));
            let info = engine.backup(to);
            (info, format!("backed up {dir} to {to}"))
        }
        BackupAction::Check(at) => (backup::verify(env, at), format!("{at} is intact")),
        BackupAction::Restore(from) => (
            backup::restore(env, from, dir),
            format!("restored {from} to {dir}"),
        ),
    };
    let info = info.unwrap_or_else(|e| fail_io(&e.to_string()));
    println!(
        "youdahedb-server: {done} ({} tables, {} bytes)",
        info.tables, info.bytes
    );
    if !matches!(action, BackupAction::Check(_)) {
        println!("youdahedb-server: logins are not part of a backup; keep the users file too");
    }
}

fn fail(message: &str) -> ! {
    eprintln!("youdahedb-server: {message}");
    std::process::exit(2);
}

// 1, not 2: the configuration was fine, the machine wasn't (a supervisor
// may retry this; a config error it shouldn't)
fn fail_io(message: &str) -> ! {
    eprintln!("youdahedb-server: {message}");
    std::process::exit(1);
}

fn usage_fail(message: &str) -> ! {
    eprintln!("youdahedb-server: {message}\n{USAGE}");
    std::process::exit(2);
}

fn read_config(path: &str) -> Config {
    let env = std_env();
    let file = env
        .open_read(Path::new(path))
        .unwrap_or_else(|e| fail(&format!("can't read config {path}: {e}")));
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG_FILE + 1)
        .read_to_end(&mut bytes)
        .unwrap_or_else(|e| fail(&format!("can't read config {path}: {e}")));
    if bytes.len() as u64 > MAX_CONFIG_FILE {
        fail(&format!(
            "config {path} is larger than {} bytes",
            MAX_CONFIG_FILE
        ));
    }
    let text =
        String::from_utf8(bytes).unwrap_or_else(|_| fail(&format!("config {path} is not UTF-8")));
    Config::parse(&text, path).unwrap_or_else(|e| fail(&e.to_string()))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() == 1 && (args[0] == "--version" || args[0] == "-V") {
        println!("youdahedb-server {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.iter().any(|a| a == "-h" || a == "--help")
        && !args
            .iter()
            .any(|a| a == "--config" || FLAGS.iter().any(|(f, _)| f == a))
    {
        println!(
            "{USAGE}\n\n--add-user sets the user's password and access: read-only with \
             --read-only (the server refuses its writes; use one for AI agents), read-write \
             without it, even for an existing read-only user.\n\nFlags override the config file. Every setting, with its default \
             (the config file's [section] key = value):\n\n{}",
            Config::help()
        );
        return;
    }

    // the file first, wherever --config sits, so flags always win
    let mut config_path = None;
    let mut print = false;
    let mut action = None;
    let mut iterations = None;
    let mut backup_action = None;
    let mut read_only = false;
    let mut flags: Vec<(&str, &str, String)> = Vec::new();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| {
            // `--dir --print-config` is a missing value, not a directory
            // named "--print-config"
            match it.next() {
                Some(v) if !v.starts_with('-') => v.clone(),
                _ => usage_fail(&format!("{name} needs a value")),
            }
        };
        match arg.as_str() {
            "--config" => {
                if config_path.replace(value("--config")).is_some() {
                    usage_fail("--config given twice");
                }
            }
            "--print-config" => print = true,
            "--add-user" | "--remove-user" => {
                let name = value(arg);
                let a = if arg == "--add-user" {
                    UserAction::Add(name, false)
                } else {
                    UserAction::Remove(name)
                };
                if action.replace(a).is_some() {
                    usage_fail("one --add-user or --remove-user at a time");
                }
            }
            "--backup" | "--check-backup" | "--restore" => {
                let path = value(arg);
                let a = match arg.as_str() {
                    "--backup" => BackupAction::Write(path),
                    "--check-backup" => BackupAction::Check(path),
                    _ => BackupAction::Restore(path),
                };
                if backup_action.replace(a).is_some() {
                    usage_fail("--backup, --check-backup and --restore: one at a time");
                }
            }
            "--read-only" => read_only = true,
            "--iterations" => {
                iterations = Some(
                    value("--iterations")
                        .parse::<u32>()
                        .unwrap_or_else(|_| usage_fail("--iterations takes a number")),
                )
            }
            "--allow-plaintext-remote" => flags.push((
                "--allow-plaintext-remote",
                "server.allow_plaintext_remote",
                "true".into(),
            )),
            other => match FLAGS.iter().find(|(f, _)| *f == other) {
                Some(&(flag, key)) => flags.push((flag, key, value(flag))),
                None => usage_fail(&format!("unknown argument {other:?}")),
            },
        }
    }

    let mut cfg = match &config_path {
        Some(path) => read_config(path),
        None => Config::default(),
    };
    for (flag, key, raw) in &flags {
        cfg.set_flag(key, raw, flag)
            .unwrap_or_else(|e| fail(&e.to_string()));
    }
    let mut server_cfg = cfg.server_config().unwrap_or_else(|e| fail(&e.to_string()));
    if backup_action.is_some() && (print || action.is_some()) {
        usage_fail("--backup, --check-backup and --restore go with --dir and --config only");
    }
    if matches!(backup_action, Some(BackupAction::Restore(_)))
        && !flags.iter().any(|(flag, ..)| *flag == "--dir")
    {
        usage_fail("--restore needs --dir, the new directory to restore to");
    }
    if print && action.is_some() {
        usage_fail("--print-config can't be combined with --add-user or --remove-user");
    }
    if print {
        print!("{}", cfg.to_toml());
        return;
    }
    let env = std_env();
    let action = match action {
        Some(UserAction::Add(name, _)) => Some(UserAction::Add(name, read_only)),
        _ if read_only => usage_fail("--read-only only goes with --add-user"),
        other => other,
    };
    if let Some(action) = action {
        return edit_users(&env, &cfg, action, iterations);
    }
    if iterations.is_some() {
        usage_fail("--iterations only goes with --add-user");
    }
    if let Some(action) = backup_action {
        return run_backup(&env, &cfg, action);
    }
    server_cfg.users = cfg
        .load_users(&env)
        .unwrap_or_else(|e| fail(&e.to_string()));
    if server_cfg.users.as_ref().is_some_and(|u| u.is_empty()) {
        eprintln!("youdahedb-server: WARNING: the users file has no users; nobody can log in");
    }

    let dir = cfg.storage.dir.clone();
    let engine = Engine::open_with_config(&std_env(), &cfg)
        .unwrap_or_else(|e| fail_io(&format!("can't open {dir}: {e}")));
    let server =
        Server::start(engine, &std_env(), server_cfg).unwrap_or_else(|e| fail_io(&e.to_string()));
    println!("youdahedb-server: serving {dir} on {}", server.local_addr());
    if let Some(note) = cfg_users_note(&cfg) {
        println!("youdahedb-server: {note}");
    }
    if !is_loopback_addr(&server.local_addr()) {
        if cfg.server.users_file.is_empty() {
            eprintln!(
                "youdahedb-server: WARNING: no authentication or encryption; anyone who can \
                 reach this port can read and write everything"
            );
        } else {
            eprintln!(
                "youdahedb-server: WARNING: no encryption; anyone on the network path can \
                 read the traffic and take over a session after login (tunnel it through \
                 stunnel, spiped or WireGuard)"
            );
        }
    }
    loop {
        std::thread::park();
    }
}

fn cfg_users_note(cfg: &Config) -> Option<String> {
    if cfg.server.users_file.is_empty() {
        None
    } else {
        Some(format!(
            "logins required (SCRAM-SHA-256, users in {})",
            cfg.server.users_file
        ))
    }
}
