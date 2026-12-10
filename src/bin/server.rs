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
use std::path::Path;

use youdaheDB::config::{Config, MAX_CONFIG_FILE};
use youdaheDB::env::std_env;
use youdaheDB::server::{is_loopback_addr, Server};
use youdaheDB::Engine;

const USAGE: &str = "usage: youdahedb-server [--config FILE] [--print-config] [--dir PATH] \
[--listen IP:PORT] [--max-connections N] [--memory-budget SIZE] [--memtable-size SIZE] \
[--compaction-rate SIZE|unlimited] [--allow-plaintext-remote]";

// flag -> config key; each takes a value
const FLAGS: &[(&str, &str)] = &[
    ("--dir", "storage.dir"),
    ("--listen", "server.listen"),
    ("--max-connections", "server.max_connections"),
    ("--memory-budget", "server.memory_budget"),
    ("--memtable-size", "storage.memtable_size"),
    ("--compaction-rate", "compaction.rate_limit_per_sec"),
];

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
    if args.iter().any(|a| a == "-h" || a == "--help")
        && !args
            .iter()
            .any(|a| a == "--config" || FLAGS.iter().any(|(f, _)| f == a))
    {
        println!(
            "{USAGE}\n\nFlags override the config file. Every setting, with its default \
             (the config file's [section] key = value):\n\n{}",
            Config::help()
        );
        return;
    }

    // the file first, wherever --config sits, so flags always win
    let mut config_path = None;
    let mut print = false;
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
    let server_cfg = cfg.server_config().unwrap_or_else(|e| fail(&e.to_string()));
    if print {
        print!("{}", cfg.to_toml());
        return;
    }

    let dir = cfg.storage.dir.clone();
    let engine = Engine::open_with_config(&std_env(), &cfg)
        .unwrap_or_else(|e| fail_io(&format!("can't open {dir}: {e}")));
    let server =
        Server::start(engine, &std_env(), server_cfg).unwrap_or_else(|e| fail_io(&e.to_string()));
    println!("youdahedb-server: serving {dir} on {}", server.local_addr());
    if !is_loopback_addr(&server.local_addr()) {
        eprintln!(
            "youdahedb-server: WARNING: no authentication or encryption; anyone who can \
             reach this port can read and write everything"
        );
    }
    loop {
        std::thread::park();
    }
}
