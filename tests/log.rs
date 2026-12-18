// #47: levels, both line formats, and that messages can't break out of their line.
#![allow(clippy::disallowed_methods)]

use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use youdaheDB::config::Config;
use youdaheDB::env::{Env, EnvRef, MemEnv};
use youdaheDB::json::{self, Limits, Value};
use youdaheDB::log::{Format, Level, Logger};
use youdaheDB::Engine;

/// A writer the test keeps a handle to, to read what was logged.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn logger() -> (Logger, Captured) {
    let out = Captured::default();
    (Logger::new(Box::new(out.clone())), out)
}

const T: Duration = Duration::from_millis(12_034);

#[test]
fn defaults_are_info_and_text() {
    let (log, _) = logger();
    assert_eq!(log.level(), Level::Info);
    assert_eq!(log.format(), Format::Text);
}

#[test]
fn text_line() {
    let (log, out) = logger();
    log.log(
        T,
        Level::Warn,
        "lsm",
        format_args!("kept the old one: {}", 7),
    );
    assert_eq!(
        out.text(),
        "t=12.034s level=warn module=lsm msg=\"kept the old one: 7\"\n"
    );
}

#[test]
fn json_line_parses_back() {
    let (log, out) = logger();
    log.set_format(Format::Json);
    log.log(T, Level::Error, "engine", format_args!("compaction failed"));
    let line = out.text();
    assert_eq!(
        line,
        "{\"t\":12.034,\"level\":\"error\",\"module\":\"engine\",\"msg\":\"compaction failed\"}\n"
    );
    let v = json::parse(line.trim_end(), Limits::default()).unwrap();
    assert_eq!(v.get("level"), Some(&Value::String("error".into())));
    assert_eq!(
        v.get("msg"),
        Some(&Value::String("compaction failed".into()))
    );
}

#[test]
fn level_filters_everything_below_it() {
    // each row: the logger's level, then which of error/warn/info/debug get written
    let rows = [
        (Level::Error, [true, false, false, false]),
        (Level::Warn, [true, true, false, false]),
        (Level::Info, [true, true, true, false]),
        (Level::Debug, [true, true, true, true]),
    ];
    let all = [Level::Error, Level::Warn, Level::Info, Level::Debug];
    for (at, expect) in rows {
        let (log, out) = logger();
        log.set_level(at);
        for l in all {
            assert_eq!(log.enabled(l), expect[l as usize], "{at} logger, {l} line");
            log.log(T, l, "m", format_args!("x"));
        }
        let written: Vec<bool> = all
            .iter()
            .map(|l| out.text().contains(&format!("level={l} ")))
            .collect();
        assert_eq!(written, expect, "{at} logger");
    }
}

#[test]
fn a_newline_in_a_message_stays_on_one_line() {
    for format in [Format::Text, Format::Json] {
        let (log, out) = logger();
        log.set_format(format);
        log.log(
            T,
            Level::Warn,
            "m",
            format_args!("bad\nt=0.000s level=error msg=\"fake\" \"q\" \\"),
        );
        let text = out.text();
        assert_eq!(text.lines().count(), 1, "{format}: {text}");
        if format == Format::Json {
            let v = json::parse(text.trim_end(), Limits::default()).unwrap();
            assert_eq!(
                v.get("msg"),
                Some(&Value::String(
                    "bad\nt=0.000s level=error msg=\"fake\" \"q\" \\".into()
                ))
            );
        }
    }
}

#[test]
fn time_keeps_milliseconds() {
    let (log, out) = logger();
    log.log(
        Duration::from_micros(5_007_900),
        Level::Info,
        "m",
        format_args!("x"),
    );
    log.log(Duration::ZERO, Level::Info, "m", format_args!("y"));
    let text = out.text();
    assert!(text.starts_with("t=5.007s "), "{text}");
    assert!(
        text.lines().nth(1).unwrap().starts_with("t=0.000s "),
        "{text}"
    );
}

#[test]
fn names_round_trip_and_nothing_else_parses() {
    for l in [Level::Error, Level::Warn, Level::Info, Level::Debug] {
        assert_eq!(Level::parse(l.as_str()), Some(l));
    }
    for f in [Format::Text, Format::Json] {
        assert_eq!(Format::parse(f.as_str()), Some(f));
    }
    for bad in ["", "INFO", "Info", "warning", "trace", " info"] {
        assert_eq!(Level::parse(bad), None, "{bad:?}");
    }
    for bad in ["", "JSON", "logfmt"] {
        assert_eq!(Format::parse(bad), None, "{bad:?}");
    }
}

#[test]
fn lines_from_threads_never_interleave() {
    let (log, out) = logger();
    let log = Arc::new(log);
    let msg = "x".repeat(10_000);
    std::thread::scope(|s| {
        for _ in 0..8 {
            let (log, msg) = (log.clone(), msg.clone());
            s.spawn(move || {
                for _ in 0..20 {
                    log.log(T, Level::Info, "m", format_args!("{msg}"));
                }
            });
        }
    });
    let expected = format!("t=12.034s level=info module=m msg=\"{msg}\"");
    let text = out.text();
    assert_eq!(text.lines().count(), 160);
    assert!(text.lines().all(|l| l == expected));
}

#[test]
fn an_environment_logs_on_its_own_clock_to_its_own_writer() {
    let env = MemEnv::new(1);
    let out = Captured::default();
    env.logger().set_writer(Box::new(out.clone()));
    env.advance(Duration::from_millis(2_500));
    env.logger()
        .log(env.now(), Level::Warn, "m", format_args!("x"));
    // another environment's logger is untouched
    MemEnv::new(2)
        .logger()
        .log(env.now(), Level::Warn, "m", format_args!("y"));
    assert_eq!(out.text(), "t=2.500s level=warn module=m msg=\"x\"\n");
}

#[test]
fn the_log_section_defaults_parses_and_prints_back() {
    let d = Config::default();
    assert_eq!((d.log.level, d.log.format), (Level::Info, Format::Text));

    let cfg = Config::parse("[log]\nlevel = \"debug\"\nformat = \"json\"\n", "db.toml").unwrap();
    assert_eq!(
        (cfg.log.level, cfg.log.format),
        (Level::Debug, Format::Json)
    );
    assert_ne!(cfg, d);
    assert_eq!(Config::parse(&cfg.to_toml(), "out").unwrap(), cfg);
}

#[test]
fn a_bad_log_setting_names_its_line() {
    for (src, want) in [
        (
            "[log]\nlevel = \"loud\"\n",
            "db.toml:2: log.level: expected \"error\", \"warn\", \"info\" or \"debug\", found \"loud\"",
        ),
        ("[log]\n\nlevel = 3\n", "db.toml:3: log.level: expected a \"string\""),
        (
            "[log]\nformat = \"logfmt\"\n",
            "db.toml:2: log.format: expected \"text\" or \"json\", found \"logfmt\"",
        ),
    ] {
        let e = Config::parse(src, "db.toml").unwrap_err().to_string();
        assert!(e.contains(want), "{src:?}: {e}");
    }
}

#[test]
fn opening_with_a_config_sets_the_environments_logger() {
    let env: EnvRef = Arc::new(MemEnv::new(1));
    let cfg = Config::parse(
        "[storage]\ndir = \"db\"\n[log]\nlevel = \"error\"\nformat = \"json\"\n",
        "db.toml",
    )
    .unwrap();
    let _db = Engine::open_with_config(&env, &cfg).unwrap();
    assert_eq!(env.logger().level(), Level::Error);
    assert_eq!(env.logger().format(), Format::Json);
}

// The config reaches the logger before the open, so what recovery logs (here
// a torn last WAL frame) is already in the configured format.
#[test]
fn recovery_logs_in_the_configured_format() {
    let mem = Arc::new(MemEnv::new(1));
    let env: EnvRef = mem.clone();
    let cfg = Config::parse(
        "[storage]\ndir = \"db\"\n[log]\nformat = \"json\"\n",
        "db.toml",
    )
    .unwrap();
    drop(Engine::open_with_config(&env, &cfg).unwrap());
    let db = Engine::open_with_env(&env, "db").unwrap();
    db.put("k", "v").unwrap();
    drop(db);
    let wal = env
        .read_dir(Path::new("db"))
        .unwrap()
        .into_iter()
        .filter(|p| p.to_string_lossy().ends_with(".log"))
        .max()
        .unwrap();
    env.open_append(&wal)
        .unwrap()
        .write_all(&[7, 7, 7])
        .unwrap();

    let out = Captured::default();
    mem.logger().set_writer(Box::new(out.clone()));
    mem.logger().set_format(Format::Text);
    let db = Engine::open_with_config(&env, &cfg).unwrap();
    assert_eq!(db.get("k").unwrap().as_deref(), Some("v"));

    let text = out.text();
    let line = text
        .lines()
        .find(|l| l.contains("discarding the torn last 3 bytes"))
        .unwrap_or_else(|| panic!("no torn-tail line in {text:?}"));
    let v = json::parse(line, Limits::default()).unwrap();
    assert_eq!(v.get("level"), Some(&Value::String("warn".into())));
}
