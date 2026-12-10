//! youdahedb-server: serves one data directory over TCP (#19).
//!
//!   youdahedb-server [--dir ./data] [--listen 127.0.0.1:7878]
//!                    [--max-connections 256] [--allow-plaintext-remote]
//!
//! Runs until killed. Every acknowledged write is in the WAL, so killing it
//! loses nothing that was acknowledged.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::net::{SocketAddr, ToSocketAddrs};

use youdaheDB::env::std_env;
use youdaheDB::server::{Server, ServerConfig};
use youdaheDB::Engine;

const USAGE: &str = "usage: youdahedb-server [--dir PATH] [--listen HOST:PORT] \
[--max-connections N] [--allow-plaintext-remote]";

fn fail(message: &str) -> ! {
    eprintln!("youdahedb-server: {message}\n{USAGE}");
    std::process::exit(2);
}

fn main() {
    let mut dir = String::from("./data");
    let mut cfg = ServerConfig::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = |name: &str| {
            args.next()
                .unwrap_or_else(|| fail(&format!("{name} needs a value")))
        };
        match arg.as_str() {
            "--dir" => dir = value("--dir"),
            "--listen" => {
                let raw = value("--listen");
                cfg.listen =
                    resolve(&raw).unwrap_or_else(|| fail(&format!("can't resolve {raw:?}")));
            }
            "--max-connections" => {
                cfg.max_connections = match value("--max-connections").parse() {
                    Ok(n) if n > 0 => n,
                    _ => fail("--max-connections must be a positive number"),
                }
            }
            "--allow-plaintext-remote" => cfg.allow_remote = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                return;
            }
            other => fail(&format!("unknown argument {other:?}")),
        }
    }

    let engine = Engine::open(&dir).unwrap_or_else(|e| fail(&format!("can't open {dir}: {e}")));
    let server = Server::start(engine, &std_env(), cfg).unwrap_or_else(|e| fail(&e.to_string()));
    println!("youdahedb-server: serving {dir} on {}", server.local_addr());
    if !server.local_addr().ip().is_loopback() {
        eprintln!(
            "youdahedb-server: WARNING: no authentication or encryption; anyone who can \
             reach this port can read and write everything"
        );
    }
    loop {
        std::thread::park();
    }
}

// prefers IPv4, so "localhost:7878" means 127.0.0.1
fn resolve(raw: &str) -> Option<SocketAddr> {
    let addrs: Vec<SocketAddr> = raw.to_socket_addrs().ok()?.collect();
    addrs
        .iter()
        .find(|a| a.is_ipv4())
        .or(addrs.first())
        .copied()
}
