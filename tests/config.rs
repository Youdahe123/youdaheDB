// #22: the engine and the server binary honour the configuration.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use youdaheDB::config::Config;
use youdaheDB::env::std_env;
use youdaheDB::log::Level;
use youdaheDB::Engine;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let p = std::env::temp_dir().join(format!(
            "ydb-config-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&p);
        Dir(p)
    }
    fn s(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn cfg(dir: &Dir, extra: &str) -> Config {
    let c = Config::parse(
        &format!(
            "[storage]\ndir = \"{}\"\n{extra}",
            dir.s().replace('\\', "\\\\")
        ),
        "test",
    )
    .unwrap();
    c.validate().unwrap();
    c
}

// writes `n` values of about 1 KiB
fn fill(db: &Engine, from: usize, n: usize) {
    let v = "v".repeat(1000);
    for i in from..from + n {
        db.put(&format!("k{i:06}"), &v).unwrap();
    }
}

#[test]
fn a_small_memtable_flushes_sooner() {
    let small = Dir::new("small");
    let db =
        Engine::open_with_config(&std_env(), &cfg(&small, "memtable_size = \"64KiB\"\n")).unwrap();
    fill(&db, 0, 300); // ~300 KiB
    db.wait_for_background();
    // flushes, not tables: compaction may have merged the tables already
    let flushes = db.stats().unwrap().flushes;
    assert!(
        flushes >= 3,
        "64KiB memtable: {flushes} flushes after ~300KiB"
    );

    let big = Dir::new("big");
    let db = Engine::open_with_config(&std_env(), &cfg(&big, "")).unwrap();
    fill(&db, 0, 300);
    db.wait_for_background();
    assert_eq!(db.stats().unwrap().flushes, 0, "4MiB default flushed early");
}

// The WAL replays into a memtable of the configured size, not the default:
// a reopened engine flushes at the configured size too.
#[test]
fn the_size_holds_after_a_reopen() {
    let dir = Dir::new("reopen");
    let c = cfg(&dir, "memtable_size = \"64KiB\"\n");
    {
        let db = Engine::open_with_config(&std_env(), &c).unwrap();
        fill(&db, 0, 40); // ~40 KiB, below the size: stays in the WAL
        db.wait_for_background();
        assert_eq!(db.stats().unwrap().flushes, 0);
    }
    let db = Engine::open_with_config(&std_env(), &c).unwrap();
    assert_eq!(db.get("k000000").unwrap().map(|v| v.len()), Some(1000));
    fill(&db, 40, 30); // ~70 KiB in all: over 64 KiB only counting the replay
    db.wait_for_background();
    assert!(
        db.stats().unwrap().flushes >= 1,
        "replayed entries didn't count toward the configured size"
    );
}

#[test]
fn the_rate_limit_is_applied() {
    let dir = Dir::new("rate");
    let db = Engine::open_with_config(
        &std_env(),
        &cfg(&dir, "[compaction]\nrate_limit_per_sec = \"32MiB\"\n"),
    )
    .unwrap();
    assert_eq!(db.compaction_rate(), 32 << 20);
}

#[test]
fn an_invalid_config_is_refused_before_the_dir_is_made() {
    let dir = Dir::new("invalid");
    let mut c = Config::default();
    c.storage.dir = dir.s().into();
    c.compaction.l0_stop = 2;
    let e = Engine::open_with_config(&std_env(), &c).err().unwrap();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    assert!(e.to_string().contains("compaction.l0_stop"), "{e}");
    assert!(!dir.0.exists());
}

// ---- the binary ----

fn server(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
        .args(args)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn write(dir: &Path, name: &str, body: &str) -> String {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    p.to_str().unwrap().into()
}

#[test]
fn print_config_shows_file_then_flags_and_reads_back() {
    let home = Dir::new("print");
    let data = home.0.join("data");
    let file = write(
        &home.0,
        "db.toml",
        &format!(
            "[storage]\ndir = \"{}\"\nmemtable_size = \"8MiB\"\n[server]\nmax_connections = 10\n",
            data.to_str().unwrap().replace('\\', "\\\\")
        ),
    );
    // the flag comes before --config and still wins
    let out = server(&[
        "--max-connections",
        "20",
        "--config",
        &file,
        "--print-config",
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let printed = Config::parse(&text(&out.stdout), "stdout").unwrap();
    assert_eq!(printed.storage.memtable_size, 8 << 20);
    assert_eq!(printed.server.max_connections, 20);
    assert_eq!(printed.storage.dir, data.to_str().unwrap());
    assert!(!data.exists(), "--print-config opened the data dir");

    let defaults = server(&["--print-config"]);
    assert!(defaults.status.success());
    assert_eq!(
        Config::parse(&text(&defaults.stdout), "stdout").unwrap(),
        Config::default()
    );
}

#[test]
fn bad_settings_exit_2_naming_where_they_came_from() {
    let home = Dir::new("bad");
    let data = home.0.join("data");
    let file = write(
        &home.0,
        "db.toml",
        &format!(
            "[storage]\ndir = \"{}\"\n[compaction]\nl0_trigger = 8\nl0_stop = 4\n",
            data.to_str().unwrap().replace('\\', "\\\\")
        ),
    );
    for (args, want) in [
        (
            vec!["--config", file.as_str()],
            "db.toml:5: compaction.l0_stop = 4: must be greater than",
        ),
        (
            vec!["--max-connections", "0"],
            "--max-connections: server.max_connections = 0",
        ),
        (vec!["--listen", "0.0.0.0:7878"], "allow_plaintext_remote"),
        (vec!["--listen", "example.com:1"], "must be IP:PORT"),
        (vec!["--memtable-size", "4MB"], "ambiguous"),
        (vec!["--log-level", "loud"], "--log-level: log.level"),
        (
            vec!["--config", "/nonexistent/ydb.toml"],
            "can't read config /nonexistent/ydb.toml",
        ),
        (vec!["--bogus"], "unknown argument"),
        (vec!["--dir"], "--dir needs a value"),
        (
            vec!["--dir", "--listen", "127.0.0.1:0"],
            "--dir needs a value",
        ),
        (
            vec!["--config", file.as_str(), "--config", file.as_str()],
            "given twice",
        ),
    ] {
        // --print-config first: a parsing bug must not start a real server
        let mut a = vec!["--print-config"];
        a.extend(&args);
        let out = server(&a);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let err = text(&out.stderr);
        assert!(err.contains(want), "{args:?}: {err}");
        assert!(out.stdout.is_empty(), "{args:?}");
    }
    assert!(!data.exists(), "a bad config created the data dir");
}

// #47: the flag beats the file, which beats the default (info)
#[test]
fn log_level_flag_beats_the_file() {
    let home = Dir::new("log");
    let file = write(&home.0, "db.toml", "[log]\nlevel = \"warn\"\n");
    for (args, want) in [
        (vec![], Level::Info),
        (vec!["--config", file.as_str()], Level::Warn),
        (
            vec!["--log-level", "debug", "--config", file.as_str()],
            Level::Debug,
        ),
    ] {
        let mut a = vec!["--print-config"];
        a.extend(&args);
        let out = server(&a);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        let printed = Config::parse(&text(&out.stdout), "stdout").unwrap();
        assert_eq!(printed.log.level, want, "{args:?}");
    }
}

#[test]
fn oversized_and_non_utf8_files_are_refused() {
    let home = Dir::new("huge");
    let big = write(&home.0, "big.toml", &"#".repeat((1 << 20) + 1));
    let out = server(&["--config", &big, "--print-config"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        text(&out.stderr).contains("larger than"),
        "{}",
        text(&out.stderr)
    );

    let p = home.0.join("bin.toml");
    std::fs::write(&p, b"[storage]\ndir = \"\xff\"\n").unwrap();
    let out = server(&["--config", p.to_str().unwrap(), "--print-config"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("not UTF-8"));
}

#[test]
fn help_lists_every_setting() {
    let out = server(&["--help"]);
    assert!(out.status.success());
    let h = text(&out.stdout);
    for key in [
        "storage.memtable_size",
        "compaction.rate_limit_per_sec",
        "server.write_timeout",
    ] {
        assert!(h.contains(key), "{key} missing from --help");
    }
}

// docs/config.md shows the defaults; it must say what --print-config says
#[test]
fn the_docs_show_the_real_defaults() {
    let doc =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/docs/config.md")).unwrap();
    let start = doc.find("```toml\n").expect("a ```toml block") + "```toml\n".len();
    let end = start + doc[start..].find("```").unwrap();
    assert_eq!(&doc[start..end], Config::default().to_toml());
}

#[test]
fn the_server_prints_its_version() {
    // the release workflow checks this against the tag (#124)
    for flag in ["--version", "-V"] {
        let out = Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
            .arg(flag)
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag}");
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("youdahedb-server {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[test]
fn version_with_other_flags_starts_nothing() {
    // `--version` only answers on its own; mixed with real flags it's a usage
    // error that exits 2 before the data directory is made or a port bound,
    // never a server that starts and ignores it (#124)
    let dir = Dir::new("version-mixed");
    for args in [
        vec!["--version", "--dir", dir.s()],
        vec!["--dir", dir.s(), "-V"],
        vec!["--version", "--print-config"],
        vec!["--version", "--version"],
    ] {
        let out = server(&args);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            text(&out.stderr)
        );
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(!dir.0.exists(), "{args:?} made the data dir");
    }
}
