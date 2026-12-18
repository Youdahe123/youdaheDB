//! Structured logging (#47), std only.
//!
//! One line per event, as text or JSON:
//!
//! ```text
//! t=12.034s level=warn module=youdaheDB::lsm msg="manifest: adopting uncommitted tables [7]"
//! {"t":12.034,"level":"warn","module":"youdaheDB::lsm","msg":"manifest: adopting uncommitted tables [7]"}
//! ```
//!
//! `t` is the time since the environment started, from `Env::now`, so a
//! simulated clock gives the same log on every run. Lines go to stderr unless
//! a writer is passed in, which is how tests read them. The level and format
//! can change after the logger is made: the shared production environment
//! exists before the configuration is read.
//!
//! ```
//! use std::time::Duration;
//! use youdaheDB::log::{Format, Level, Logger};
//!
//! let log = Logger::stderr();
//! assert!(log.enabled(Level::Warn));
//! assert!(!log.enabled(Level::Debug)); // info is the default
//! log.set_format(Format::Json);
//! log.log(Duration::from_millis(1500), Level::Info, "doc", format_args!("hello"));
//! ```

use std::any::Any;
use std::fmt;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// How much an event matters, most severe first: a logger at a level
/// writes that level and everything above it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Something stopped working and needs someone to act.
    Error,
    /// Something went wrong and was handled.
    Warn,
    #[default]
    Info,
    Debug,
}

impl Level {
    const ALL: [Level; 4] = [Level::Error, Level::Warn, Level::Info, Level::Debug];

    pub fn as_str(self) -> &'static str {
        match self {
            Level::Error => "error",
            Level::Warn => "warn",
            Level::Info => "info",
            Level::Debug => "debug",
        }
    }

    pub fn parse(s: &str) -> Option<Level> {
        Level::ALL.into_iter().find(|l| l.as_str() == s)
    }
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    #[default]
    Text,
    Json,
}

impl Format {
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Text => "text",
            Format::Json => "json",
        }
    }

    pub fn parse(s: &str) -> Option<Format> {
        [Format::Text, Format::Json]
            .into_iter()
            .find(|f| f.as_str() == s)
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

struct Out {
    format: Format,
    // None is stderr
    writer: Option<Box<dyn Write + Send>>,
}

/// Writes log lines at or above its level. Shared between threads; each
/// line is written whole, so lines from different threads never interleave.
pub struct Logger {
    // a Level as u8, read without the lock so a filtered-out line costs one load
    level: AtomicU8,
    out: Mutex<Out>,
}

impl Logger {
    /// Writes to `writer`, at `info`, as text.
    pub fn new(writer: Box<dyn Write + Send>) -> Logger {
        let log = Logger::stderr();
        log.set_writer(writer);
        log
    }

    pub fn stderr() -> Logger {
        Logger {
            level: AtomicU8::new(Level::Info as u8),
            out: Mutex::new(Out {
                format: Format::Text,
                writer: None,
            }),
        }
    }

    /// Sends later lines to `writer`: how a test reads an environment's log.
    pub fn set_writer(&self, writer: Box<dyn Write + Send>) {
        self.lock().writer = Some(writer);
    }

    pub fn level(&self) -> Level {
        Level::ALL[usize::from(self.level.load(Ordering::Relaxed))]
    }

    pub fn set_level(&self, level: Level) {
        self.level.store(level as u8, Ordering::Relaxed);
    }

    pub fn format(&self) -> Format {
        self.lock().format
    }

    pub fn set_format(&self, format: Format) {
        self.lock().format = format;
    }

    /// Check before building an expensive message.
    pub fn enabled(&self, level: Level) -> bool {
        level <= self.level()
    }

    /// Writes one line if `level` is enabled. `now` is the environment's
    /// clock, `module` where the event happened. A failed write to a writer
    /// is dropped: losing a log line must never fail the operation being
    /// logged. That includes stderr: a closed pipe (EPIPE) drops the line
    /// instead of panicking, since many log calls sit outside panic
    /// catchers (connection cleanup, the flusher, drops).
    pub fn log(&self, now: Duration, level: Level, module: &str, msg: fmt::Arguments<'_>) {
        if !self.enabled(level) {
            return;
        }
        // Format before taking the lock: a Display that logs would deadlock.
        let format = self.lock().format;
        let line = format_line(format, now, level, module, &msg.to_string());
        let mut out = self.lock();
        match &mut out.writer {
            Some(w) => {
                let _ = w.write_all(line.as_bytes()).and_then(|()| w.flush());
            }
            None => write_stderr(&line),
        }
    }

    // a panic while holding the lock leaves nothing half-done worth refusing
    fn lock(&self) -> MutexGuard<'_, Out> {
        self.out.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Default for Logger {
    fn default() -> Self {
        Logger::stderr()
    }
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger")
            .field("level", &self.level())
            .field("format", &self.format())
            .finish_non_exhaustive()
    }
}

/// What a caught panic said: the text of `panic!("...")`, or empty if it
/// carried something else.
pub(crate) fn panic_message(panic: &(dyn Any + Send)) -> String {
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

// The message is quoted and escaped in both formats, so a newline in it
// can't start a fake log line.
// The unit tests go through eprint!, which the test harness captures, so
// a test's expected warnings stay out of passing tests' output. Elsewhere a
// failed write is dropped.
#[cfg(test)]
fn write_stderr(line: &str) {
    eprint!("{line}");
}

#[cfg(not(test))]
fn write_stderr(line: &str) {
    use std::io::Write as _;
    let mut err = std::io::stderr().lock();
    let _ = err.write_all(line.as_bytes()).and_then(|()| err.flush());
}

fn format_line(format: Format, now: Duration, level: Level, module: &str, msg: &str) -> String {
    let t = format!("{}.{:03}", now.as_secs(), now.subsec_millis());
    let mut line = String::new();
    match format {
        Format::Text => {
            line.push_str(&format!("t={t}s level={level} module={module} msg="));
            crate::json::write_string(&mut line, msg);
        }
        Format::Json => {
            line.push_str(&format!("{{\"t\":{t},\"level\":\"{level}\",\"module\":"));
            crate::json::write_string(&mut line, module);
            line.push_str(",\"msg\":");
            crate::json::write_string(&mut line, msg);
            line.push('}');
        }
    }
    line.push('\n');
    line
}

/// `log_error!(env, "format", args...)`: an error through `env`'s logger,
/// on `env`'s clock, naming the calling module.
macro_rules! log_error {
    ($env:expr, $($arg:tt)+) => {
        $crate::log::log!($env, $crate::log::Level::Error, $($arg)+)
    };
}

/// Like [`log_error!`], at `warn`.
macro_rules! log_warn {
    ($env:expr, $($arg:tt)+) => {
        $crate::log::log!($env, $crate::log::Level::Warn, $($arg)+)
    };
}

macro_rules! log {
    ($env:expr, $level:expr, $($arg:tt)+) => {{
        let env = &$env;
        env.logger()
            .log(env.now(), $level, module_path!(), format_args!($($arg)+))
    }};
}

pub(crate) use {log, log_error, log_warn};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panics_message_is_its_text_or_empty() {
        let text = |f: fn()| panic_message(&*std::panic::catch_unwind(f).unwrap_err());
        assert_eq!(text(|| panic!("plain")), "plain");
        assert_eq!(text(|| panic!("formatted {}", 7)), "formatted 7");
        assert_eq!(text(|| std::panic::panic_any(7_u32)), "");
    }
}

#[cfg(test)]
mod epipe_tests {
    use super::*;

    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::ErrorKind::BrokenPipe.into())
        }
    }

    #[test]
    fn a_broken_writer_drops_the_line_without_panicking() {
        let l = Logger::new(Box::new(Broken));
        l.log(Duration::ZERO, Level::Error, "t", format_args!("gone"));
    }

    #[test]
    fn json_lines_escape_line_splitters_and_terminal_escapes() {
        let line = format_line(
            Format::Json,
            Duration::ZERO,
            Level::Warn,
            "t",
            "a\u{85}b\u{2028}c\u{9b}31md\u{7f}",
        );
        assert_eq!(line.matches('\n').count(), 1, "{line}");
        for c in ['\u{85}', '\u{2028}', '\u{9b}', '\u{7f}'] {
            assert!(!line.contains(c), "{line:?}");
        }
        assert!(
            line.contains("\\u0085") && line.contains("\\u2028"),
            "{line}"
        );
    }
}
