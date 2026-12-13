//! youdahedb-mcp: youdaheDB as Model Context Protocol tools for AI agents
//! (#129), over stdio. Everything but flag parsing is in
//! `youdaheDB::mcp`; `docs/mcp.md` has the setup.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::path::Path;

use youdaheDB::client::read_password_file;
use youdaheDB::mcp::{parse_args, McpServer, Remote, Writes, USAGE};

fn fail(message: &str) -> ! {
    eprintln!("youdahedb-mcp: {message}\n\n{USAGE}");
    std::process::exit(2);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return;
    }
    if args.len() == 1 && (args[0] == "--version" || args[0] == "-V") {
        println!("youdahedb-mcp {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let cfg = parse_args(&args).unwrap_or_else(|e| fail(&e));
    // the shared reader: a regular file, chmod 600 on unix, first line
    let password = cfg
        .password_file
        .as_ref()
        .map(|p| read_password_file(Path::new(p)).unwrap_or_else(|e| fail(&e.to_string())));
    let db = Remote::new(&cfg, password.as_deref()).unwrap_or_else(|e| fail(&e));
    let writes = match &cfg.writes {
        Writes::Off => "writes off".to_string(),
        Writes::All => "WRITES ON".to_string(),
        Writes::Collections(c) => format!(
            "document writes on for {}",
            c.iter().cloned().collect::<Vec<_>>().join(",")
        ),
    };
    eprintln!(
        "youdahedb-mcp {}: serving MCP on stdio for {} ({}, user {})",
        env!("CARGO_PKG_VERSION"),
        cfg.addr,
        writes,
        cfg.user.as_deref().unwrap_or("none")
    );
    let mut server = McpServer::new(db, cfg);
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    if let Err(e) = server.run(&mut stdin.lock(), &mut stdout.lock()) {
        eprintln!("youdahedb-mcp: {e}");
        std::process::exit(1);
    }
}
