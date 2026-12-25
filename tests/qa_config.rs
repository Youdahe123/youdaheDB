// QA (#22): adversarial tests for the config parser, validation, the
// binary's flag handling and the engine honouring the configuration.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use youdaheDB::config::Config;
use youdaheDB::env::std_env;
use youdaheDB::Engine;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let p = std::env::temp_dir().join(format!(
            "ydb-qa-config-{tag}-{}-{}",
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

fn parse(src: &str) -> Result<Config, String> {
    Config::parse(src, "qa.toml").map_err(|e| e.to_string())
}

fn ok(src: &str) -> Config {
    parse(src).unwrap_or_else(|e| panic!("{src:?} should parse: {e}"))
}

fn bad(src: &str) -> String {
    match parse(src) {
        Ok(c) => panic!("{src:?} should be rejected, got {c:?}"),
        Err(e) => e,
    }
}

// ---- parser edge cases ----

#[test]
fn whitespace_variants_are_accepted() {
    for src in [
        "[storage]\ndir=\"x\"\n",
        "[storage]\ndir  =\t\"x\"\t\n",
        "\t[storage]\t\n\t dir = \"x\"   # c\n",
        "[ storage ]\ndir = \"x\"\n",
        "[\tstorage\t]\ndir = \"x\"\n",
        "[storage]# comment right after\ndir = \"x\"#c\n",
        "[storage]\r\ndir = \"x\"\r\n",
        "\u{feff}[storage]\ndir = \"x\"",
        "[storage]\ndir = \"x\"", // no trailing newline
    ] {
        assert_eq!(ok(src).storage.dir, "x", "{src:?}");
    }
}

#[test]
fn odd_whitespace_and_stray_characters_are_rejected() {
    for src in [
        "[storage]\ndir\u{a0}= \"x\"\n",    // NBSP in key
        "[storage]\ndir = \"x\"\u{a0}\n",   // NBSP after value
        "[storage]\ndir = \"x\"\u{0b}\n",   // vertical tab
        "[storage]\ndir = \"x\"\u{0c}\n",   // form feed
        "[storage]\ndir = \"x\"\rjunk\n",   // lone CR
        "[storage]\ndir = \"x\" \"y\"\n",   // two strings
        "[storage]\ndir = \"x\"y\n",        // junk after string
        "[storage]\ndír = \"x\"\n",         // unicode key
        "[storage]\n\u{feff}dir = \"x\"\n", // BOM not at start
        "[stor age]\ndir = \"x\"\n",
        "[Storage]\n",
        "[storage]]\n",
        "[storage\n",
        "[]\n",
        "[ ]\n",
        "[[storage]]\n",
        "[storage.x]\n",
        "[\"storage\"]\n",
        "[storage] = 1\n",
        "[storage]\n=\"x\"\n",
        "[storage]\n= = =\n",
        "[storage]\ndir\n",
        "[storage]\ndir =\n",
        "[storage]\ndir = # nothing\n",
        "[storage]\ndir == \"x\"\n",
        "[storage]\n\"dir\" = \"x\"\n",
        "[storage]\nstorage.dir = \"x\"\n",
        "dir = \"x\"\n", // no section
        "[storage]\n[storage]\n",
        "[storage]\ndir = \"a\"\ndir = \"a\"\n",
        "[storage]\nDIR = \"x\"\n",
        "[storage]\nlisten = \"127.0.0.1:1\"\n", // key from another section
        "\u{0}",
        "[storage]\ndir = \"a\u{1}b\"\n",
        "[storage]\ndir = \"a\u{7f}b\"\n",
        "[storage]\ndir = \"a\u{85}b\"\n", // C1 control (NEL)
    ] {
        bad(src);
    }
}

#[test]
fn strings_with_equals_hash_brackets_and_unicode() {
    for (lit, want) in [
        ("\"a=b\"", "a=b"),
        ("\"a = b = c\"", "a = b = c"),
        ("\"#not a comment\"", "#not a comment"),
        ("\"[storage]\"", "[storage]"),
        ("\"\"", ""),
        ("\"日本語/データ\"", "日本語/データ"),
        ("\"emoji \u{1F600}\"", "emoji \u{1F600}"),
        ("\"a\\\"b\"", "a\"b"),
        ("\"a\\\\\"", "a\\"),
        ("\"\\\\\\\\\"", "\\\\"),
        ("\"tab\\there\"", "tab\there"),
        ("\"nl\\nhere\"", "nl\nhere"),
        ("\"a\tb\"", "a\tb"), // a literal tab is allowed
        ("\"x\" # trailing \"quoted\" comment", "x"),
    ] {
        let c = ok(&format!("[storage]\ndir = {lit}\n"));
        assert_eq!(c.storage.dir, want, "{lit}");
    }
}

#[test]
fn broken_strings_are_rejected() {
    for lit in [
        "\"abc\\",       // trailing backslash
        "\"abc\\\"",     // escaped closing quote, no close
        "\"abc",         // no close
        "\"",            // lone quote
        "\"\"\"x\"\"\"", // multi-line
        "'x'",           // literal string
        "\"\\r\"",       // unsupported escape
        "\"\\u0041\"",   // unsupported escape
        "\"\\x41\"",
        "\"\\ \"",
        "\"\\0\"",
        "x",         // bare word
        "unlimited", // bare word
        "[\"x\"]",   // array
        "{ a = 1 }", // inline table
        "\"a\" \\",  // junk after
    ] {
        bad(&format!("[storage]\ndir = {lit}\n"));
    }
}

#[test]
fn integer_edge_cases() {
    let c = ok("[server]\nmax_connections = 1_0_0\n");
    assert_eq!(c.server.max_connections, 100);
    let c = ok("[storage]\nmemtable_size = 18446744073709551615\n");
    assert_eq!(c.storage.memtable_size, u64::MAX);
    let c = ok("[storage]\nmemtable_size = 0\n");
    assert_eq!(c.storage.memtable_size, 0);
    for v in [
        "18446744073709551616",
        "99999999999999999999999999",
        "-0",
        "-1",
        "+1",
        "01",
        "00",
        "0_0",
        "0x10",
        "0o7",
        "0b1",
        "1__0",
        "_1",
        "1_",
        "1.0",
        "1e3",
        "1E3",
        "inf",
        "nan",
        "1979-05-27",
        "07:32:00",
        "4MiB",
        "1 2",
        "１２", // fullwidth digits
    ] {
        bad(&format!("[storage]\nmemtable_size = {v}\n"));
    }
}

#[test]
fn size_and_duration_strings() {
    let size = |s: &str| {
        ok(&format!("[storage]\nmemtable_size = \"{s}\"\n"))
            .storage
            .memtable_size
    };
    assert_eq!(size("64KiB"), 64 << 10);
    assert_eq!(size("4 MiB"), 4 << 20);
    assert_eq!(size("1_024KiB"), 1 << 20);
    assert_eq!(size("1GiB"), 1 << 30);
    assert_eq!(size("100B"), 100);
    assert_eq!(size("100"), 100);
    assert_eq!(size("0KiB"), 0);
    for s in [
        "",
        " ",
        " 4MiB",
        "4MiB ",
        "4mib",
        "4MIB",
        "4KB",
        "4MB",
        "4kB",
        "4K",
        "4M",
        "4G",
        "4k",
        "4 KiB B",
        "4_MiB",
        "-4MiB",
        "+4MiB",
        "04MiB",
        "4.5MiB",
        "MiB",
        "16777216TiB",
        "4 \tMiB",
        "4PiB",
        "4\u{a0}MiB",
    ] {
        bad(&format!("[storage]\nmemtable_size = \"{s}\"\n"));
    }

    let dur = |s: &str| {
        ok(&format!("[server]\nidle_timeout = \"{s}\"\n"))
            .server
            .idle_timeout
    };
    assert_eq!(dur("500ms"), Duration::from_millis(500));
    assert_eq!(dur("10s"), Duration::from_secs(10));
    assert_eq!(dur("5m"), Duration::from_secs(300));
    assert_eq!(dur("1h"), Duration::from_secs(3600));
    assert_eq!(dur("1 h"), Duration::from_secs(3600));
    for s in [
        "",
        "10",
        "10S",
        "10sec",
        "1d",
        "1us",
        "1.5s",
        "-1s",
        "18446744073709551615h",
        "s",
        "1s ",
    ] {
        bad(&format!("[server]\nidle_timeout = \"{s}\"\n"));
    }
    bad("[server]\nidle_timeout = 10\n");
    bad("[server]\nidle_timeout = true\n");

    let rate = |s: &str| {
        ok(&format!("[compaction]\nrate_limit_per_sec = {s}\n"))
            .compaction
            .rate_limit_per_sec
    };
    assert_eq!(rate("\"unlimited\""), 0);
    assert_eq!(rate("0"), 0);
    assert_eq!(rate("\"1MiB\""), 1 << 20);
    for s in [
        "unlimited",
        "\"Unlimited\"",
        "\"unlimited \"",
        "true",
        "\"\"",
    ] {
        bad(&format!("[compaction]\nrate_limit_per_sec = {s}\n"));
    }
}

#[test]
fn wrong_types_are_rejected() {
    for src in [
        "[storage]\ndir = 1\n",
        "[storage]\ndir = true\n",
        "[storage]\nmemtable_size = true\n",
        "[compaction]\nl0_trigger = \"4\"\n",
        "[compaction]\nl0_trigger = true\n",
        "[server]\nallow_plaintext_remote = \"true\"\n",
        "[server]\nallow_plaintext_remote = 1\n",
        "[server]\nallow_plaintext_remote = TRUE\n",
        "[server]\nallow_plaintext_remote = True\n",
        "[server]\nlisten = 7878\n",
    ] {
        bad(src);
    }
}

#[test]
fn errors_name_the_right_line_even_with_crlf_and_bom() {
    let e = bad("\u{feff}# a\r\n\r\n[storage]\r\ndir = \"x\"\r\nbogus = 1\r\n");
    assert!(e.starts_with("qa.toml:5: storage.bogus"), "{e}");
    let e = bad("[storage]\ndir = \"x\"\n\n\ndir = \"y\"\n");
    assert!(e.contains("qa.toml:5") && e.contains("line 2"), "{e}");
}

#[test]
fn huge_inputs_parse_without_trouble() {
    // 100k comment lines
    let mut src = "# c\n".repeat(100_000);
    src.push_str("[storage]\ndir = \"x\"\n");
    assert_eq!(ok(&src).storage.dir, "x");
    // a 1 MiB string value
    let long = "d".repeat(1 << 20);
    let c = ok(&format!("[storage]\ndir = \"{long}\"\n"));
    assert_eq!(c.storage.dir.len(), 1 << 20);
    // a 1 MiB comment line, a 1 MiB whitespace line
    let c = ok(&format!(
        "#{long}\n{}\n[server]\nmax_connections = 5\n",
        " ".repeat(1 << 20)
    ));
    assert_eq!(c.server.max_connections, 5);
    // an error on line 200_001 is reported there
    let e = bad(&format!("{}nope\n", "\n".repeat(200_000)));
    assert!(e.starts_with("qa.toml:200001:"), "{e}");
    // a huge integer literal is an error, not a panic or a hang
    bad(&format!(
        "[storage]\nmemtable_size = {}\n",
        "9".repeat(1 << 20)
    ));
    // a huge run of backslashes
    bad(&format!(
        "[storage]\ndir = \"{}\n",
        "\\".repeat((1 << 20) + 1)
    ));
    let c = ok(&format!("[storage]\ndir = \"{}\"\n", "\\".repeat(1 << 20)));
    assert_eq!(c.storage.dir.len(), 1 << 19);
}

// ---- round trip ----

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn random_dir(r: &mut Rng) -> String {
    let alphabet: &[char] = &[
        'a',
        'Z',
        '0',
        ' ',
        '/',
        '.',
        '"',
        '\\',
        '#',
        '=',
        '[',
        ']',
        '\t',
        '\n',
        'é',
        '日',
        '\u{1F600}',
        '\'',
        '\u{feff}',
        '\u{2028}',
    ];
    let n = r.below(20) as usize + 1;
    (0..n)
        .map(|_| alphabet[r.below(alphabet.len() as u64) as usize])
        .collect()
}

fn random_config(r: &mut Rng) -> Config {
    let mut c = Config::default();
    c.storage.dir = random_dir(r);
    c.storage.memtable_size = match r.below(3) {
        0 => (64 << 10) + r.below((256 << 20) - (64 << 10) + 1),
        1 => (r.below(4096) + 64) << 10,
        _ => (r.below(256) + 1) << 20,
    };
    c.compaction.l0_trigger = 2 + r.below(63);
    c.compaction.l0_stop = c.compaction.l0_trigger + 1 + r.below(256 - c.compaction.l0_trigger);
    c.compaction.level_base = (1 << 20) + r.below((1 << 40) - (1 << 20) + 1);
    c.compaction.level_multiplier = 2 + r.below(99);
    c.compaction.table_target = (64 << 10) + r.below(c.compaction.level_base - (64 << 10) + 1);
    c.compaction.rate_limit_per_sec = if r.below(2) == 0 {
        0
    } else {
        (64 << 10) + r.below(1 << 34)
    };
    c.server.listen = match r.below(3) {
        0 => format!("127.0.0.1:{}", r.below(65536)),
        1 => format!("[::1]:{}", r.below(65536)),
        _ => format!("localhost:{}", r.below(65536)),
    };
    c.server.allow_plaintext_remote = r.below(2) == 0;
    c.server.max_connections = 1 + r.below(8192);
    c.server.memory_budget = (10 << 20) + r.below(60 << 30);
    c.server.handshake_timeout = Duration::from_millis(1000 + r.below(86_399_000));
    c.server.idle_timeout = Duration::from_secs(1 + r.below(86_399));
    c.server.frame_timeout = Duration::from_secs(60 * (1 + r.below(1439)));
    c.server.write_timeout = Duration::from_secs(3600 * (1 + r.below(24)));
    c
}

#[test]
fn round_trip_holds_for_random_valid_configs() {
    let mut r = Rng(0x9E37_79B9_7F4A_7C15);
    for i in 0..5000 {
        let c = random_config(&mut r);
        c.validate()
            .unwrap_or_else(|e| panic!("case {i}: generated invalid config: {e}"));
        let text = c.to_toml();
        let back = Config::parse(&text, "rt").unwrap_or_else(|e| panic!("case {i}: {e}\n{text}"));
        assert_eq!(back, c, "case {i}\n{text}");
        // idempotent
        assert_eq!(back.to_toml(), text, "case {i}");
        back.validate().unwrap();
    }
}

// Any Config that validates must print as a file that reads back (it is
// what --print-config prints). A dir with a control character other than
// \n and \t validates but prints a file the parser refuses.
#[test]
fn round_trip_holds_for_dirs_with_control_characters() {
    for dir in [
        "data\r",
        "a\rb",
        "a\u{1}b",
        "a\u{7f}b",
        "a\u{1b}[31mb",
        "a\u{85}b",
    ] {
        let mut c = Config::default();
        c.storage.dir = dir.into();
        if c.validate().is_err() {
            continue; // refusing it up front would also be fine
        }
        let text = c.to_toml();
        let back = Config::parse(&text, "rt");
        assert_eq!(back.as_ref().ok(), Some(&c), "dir {dir:?}: {back:?}");
    }
}

// A valid duration that isn't a whole number of milliseconds.
#[test]
fn round_trip_holds_for_sub_millisecond_durations() {
    let mut c = Config::default();
    c.server.idle_timeout = Duration::from_micros(1_000_500);
    // refused rather than printed rounded
    let e = c.validate().unwrap_err().to_string();
    assert!(e.contains("whole number of milliseconds"), "{e}");
}

// ---- validation ----

fn invalid(src: &str) -> String {
    let c = ok(src);
    c.validate().expect_err(src).to_string()
}

#[test]
fn validation_boundaries() {
    let valid = |src: &str| ok(src).validate().unwrap_or_else(|e| panic!("{src}: {e}"));
    valid("[storage]\nmemtable_size = \"64KiB\"\n");
    valid("[storage]\nmemtable_size = \"256MiB\"\n");
    invalid("[storage]\nmemtable_size = 65535\n");
    invalid("[storage]\nmemtable_size = 268435457\n");
    invalid("[storage]\nmemtable_size = 0\n");
    invalid("[storage]\nmemtable_size = 18446744073709551615\n");
    invalid("[storage]\ndir = \"\"\n");
    valid("[compaction]\nl0_trigger = 2\nl0_stop = 3\n");
    valid("[compaction]\nl0_trigger = 64\nl0_stop = 256\n");
    invalid("[compaction]\nl0_trigger = 1\nl0_stop = 3\n");
    invalid("[compaction]\nl0_trigger = 65\nl0_stop = 256\n");
    invalid("[compaction]\nl0_trigger = 4\nl0_stop = 4\n");
    invalid("[compaction]\nl0_trigger = 4\nl0_stop = 257\n");
    valid("[compaction]\nrate_limit_per_sec = 65536\n");
    invalid("[compaction]\nrate_limit_per_sec = 65535\n");
    invalid("[compaction]\nrate_limit_per_sec = 1\n");
    valid("[compaction]\nlevel_base = \"1MiB\"\ntable_target = \"1MiB\"\n");
    invalid("[compaction]\nlevel_base = \"1MiB\"\ntable_target = 1048577\n");
    invalid("[compaction]\ntable_target = 65535\n");
    invalid("[compaction]\nlevel_base = 1048575\ntable_target = \"64KiB\"\n");
    valid("[compaction]\nlevel_base = \"1TiB\"\n");
    invalid("[compaction]\nlevel_base = 1099511627777\n");
    invalid("[compaction]\nlevel_multiplier = 1\n");
    invalid("[compaction]\nlevel_multiplier = 101\n");
    valid("[server]\nmax_connections = 8192\n");
    invalid("[server]\nmax_connections = 8193\n");
    invalid("[server]\nmax_connections = 0\n");
    valid("[server]\nmemory_budget = \"64GiB\"\n");
    invalid("[server]\nmemory_budget = 68719476737\n");
    invalid("[server]\nmemory_budget = \"1MiB\"\n");
    valid("[server]\nidle_timeout = \"1s\"\n");
    valid("[server]\nidle_timeout = \"24h\"\n");
    invalid("[server]\nidle_timeout = \"999ms\"\n");
    invalid("[server]\nidle_timeout = \"86400001ms\"\n");
    invalid("[server]\nidle_timeout = \"0s\"\n");
}

#[test]
fn listen_addresses() {
    let valid = |src: &str| ok(src).validate().unwrap_or_else(|e| panic!("{src}: {e}"));
    for l in [
        "127.0.0.1:0",
        "127.1.2.3:65535",
        "[::1]:80",
        "localhost:7878",
        "[::ffff:127.0.0.1]:1",
    ] {
        valid(&format!("[server]\nlisten = \"{l}\"\n"));
    }
    // non-loopback without allow
    for l in [
        "0.0.0.0:1",
        "[::]:1",
        "10.0.0.1:1",
        "[::ffff:10.0.0.1]:1",
        "[::ffff:0.0.0.0]:1",
    ] {
        let e = invalid(&format!("[server]\nlisten = \"{l}\"\n"));
        assert!(e.contains("allow_plaintext_remote"), "{l}: {e}");
        valid(&format!(
            "[server]\nlisten = \"{l}\"\nallow_plaintext_remote = true\n"
        ));
    }
    // malformed, or a name that would need DNS
    for l in [
        "",
        "127.0.0.1",
        "127.0.0.1:",
        "127.0.0.1:65536",
        "127.0.0.1:-1",
        ":7878",
        "localhost",
        "localhost:",
        "LOCALHOST:1",
        "localhost:65536",
        "example.com:1",
        "::1:80",
        "[::1]",
        "127.0.0.1:1 ",
        " 127.0.0.1:1",
        "127.0.0.1:1\t",
        "127.0.0.1:1#x",
    ] {
        let e = invalid(&format!("[server]\nlisten = \"{l}\"\n"));
        assert!(e.contains("server.listen"), "{l:?}: {e}");
    }
}

#[test]
fn validation_reports_the_first_problem_in_key_order_with_its_origin() {
    // several bad keys: storage before compaction before server
    let e = invalid(
        "[server]\nmax_connections = 0\n[compaction]\nl0_trigger = 1\n[storage]\nmemtable_size = 1\n",
    );
    assert!(
        e.starts_with("qa.toml:6: storage.memtable_size = 1:"),
        "{e}"
    );
    // an out-of-range l0_trigger is reported before l0_stop <= l0_trigger
    let e = invalid("[compaction]\nl0_trigger = 100\nl0_stop = 3\n");
    assert!(e.starts_with("qa.toml:2: compaction.l0_trigger"), "{e}");
    // the key that was set is blamed, not the default it conflicts with
    let e = invalid("[compaction]\nl0_trigger = 20\n");
    assert!(
        e.starts_with("qa.toml:2: compaction.l0_trigger = 20:"),
        "{e}"
    );
    assert!(e.contains("compaction.l0_stop (12)"), "{e}");
    let e = invalid("[compaction]\nlevel_base = \"1MiB\"\n");
    assert!(e.starts_with("qa.toml:2: compaction.level_base"), "{e}");
}

#[test]
fn flags_override_the_file_and_are_blamed_for_errors() {
    let mut c = ok("[server]\nmax_connections = 10\n");
    c.set_flag("server.max_connections", "0", "--max-connections")
        .unwrap();
    let e = c.validate().unwrap_err().to_string();
    assert!(
        e.starts_with("--max-connections: server.max_connections = 0"),
        "{e}"
    );
    c.set_flag("server.max_connections", "1_000", "--max-connections")
        .unwrap();
    assert_eq!(c.server.max_connections, 1000);
    c.validate().unwrap();
    for (k, v) in [
        ("server.max_connections", "-1"),
        ("server.max_connections", " 5"),
        ("server.max_connections", "5MiB"),
        ("server.max_connections", ""),
        ("storage.memtable_size", "4MB"),
        ("storage.memtable_size", "\"4MiB\""),
        ("compaction.rate_limit_per_sec", "UNLIMITED"),
        ("server.allow_plaintext_remote", "yes"),
        ("storage.nope", "1"),
        ("nope", "1"),
        ("", ""),
        ("storage.dir.x", "a"),
    ] {
        assert!(c.set_flag(k, v, "--f").is_err(), "{k}={v:?}");
    }
    // a failed set leaves the old value
    assert_eq!(c.server.max_connections, 1000);
    c.set_flag("storage.memtable_size", "8388608", "--memtable-size")
        .unwrap();
    assert_eq!(c.storage.memtable_size, 8 << 20);
    c.set_flag(
        "compaction.rate_limit_per_sec",
        "unlimited",
        "--compaction-rate",
    )
    .unwrap();
    assert_eq!(c.compaction.rate_limit_per_sec, 0);
}

// ---- the binary (always --print-config first) ----

fn server(args: &[&str]) -> Output {
    assert_eq!(args.first(), Some(&"--print-config"));
    Command::new(env!("CARGO_BIN_EXE_youdahedb-server"))
        .args(args)
        .output()
        .unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn write(dir: &Path, name: &str, body: &[u8]) -> String {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    p.to_str().unwrap().into()
}

fn printed(out: &Output) -> Config {
    assert!(
        out.status.success(),
        "status {:?}: {}",
        out.status,
        text(&out.stderr)
    );
    Config::parse(&text(&out.stdout), "stdout").unwrap()
}

#[test]
fn binary_flag_edge_cases() {
    let home = Dir::new("flags");
    let data = home.0.join("data");
    let d = data.to_str().unwrap();

    // a repeated flag: the last one wins
    let c = printed(&server(&["--print-config", "--dir", "a", "--dir", d]));
    assert_eq!(c.storage.dir, d);

    // sizes with units, unlimited, plain bytes
    let c = printed(&server(&[
        "--print-config",
        "--dir",
        d,
        "--memtable-size",
        "64KiB",
        "--compaction-rate",
        "unlimited",
        "--memory-budget",
        "1GiB",
    ]));
    assert_eq!(c.storage.memtable_size, 64 << 10);
    assert_eq!(c.compaction.rate_limit_per_sec, 0);
    assert_eq!(c.server.memory_budget, 1 << 30);

    // allow + non-loopback is fine for printing; listen printed as written
    let c = printed(&server(&[
        "--print-config",
        "--dir",
        d,
        "--listen",
        "0.0.0.0:0",
        "--allow-plaintext-remote",
    ]));
    assert_eq!(c.server.listen, "0.0.0.0:0");
    assert!(c.server.allow_plaintext_remote);
    let c = printed(&server(&[
        "--print-config",
        "--dir",
        d,
        "--listen",
        "localhost:9",
    ]));
    assert_eq!(c.server.listen, "localhost:9");

    // --print-config never binds: a port already in use is fine
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = format!("127.0.0.1:{}", l.local_addr().unwrap().port());
    let c = printed(&server(&["--print-config", "--dir", d, "--listen", &port]));
    assert_eq!(c.server.listen, port);

    // every one of these must exit 2, print nothing, touch nothing
    for args in [
        vec!["--memtable-size=64KiB"],
        vec!["--dir=x"],
        vec!["--memtable-size", "64KB"],
        vec!["--memtable-size", "1KiB"],
        vec!["--memtable-size", ""],
        vec!["--max-connections", "-1"],
        vec!["--max-connections", "8193"],
        vec!["--max-connections", "1e3"],
        vec!["--compaction-rate", "1KiB"],
        vec!["--compaction-rate", "--dir"],
        vec!["--memory-budget"],
        vec!["--dir", ""],
        vec!["--listen", "[::]:1"],
        vec!["--listen", "localhost"],
        vec!["--allow-plaintext-remote", "true"],
        vec!["--print-config", "--config"],
        vec![""],
        vec!["-"],
        vec!["--"],
        vec!["--DIR", "x"],
    ] {
        let mut a = vec!["--print-config", "--dir", d];
        a.extend(&args);
        let out = server(&a);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{args:?}: {}",
            text(&out.stderr)
        );
        assert!(out.stdout.is_empty(), "{args:?}");
        assert!(!text(&out.stderr).contains("panicked"), "{args:?}");
    }
    assert!(!data.exists(), "a flag test created the data dir");
}

#[test]
fn binary_config_file_edge_cases() {
    let home = Dir::new("files");
    let data = home.0.join("data");
    let d = data.to_str().unwrap();
    let esc = d.replace('\\', "\\\\").replace('"', "\\\"");

    // CRLF + BOM + comments + odd spacing
    let f = write(
        &home.0,
        "crlf.toml",
        format!(
            "\u{feff}# hi\r\n[ storage ]\r\ndir=\"{esc}\"\r\nmemtable_size = \"8 MiB\" # x\r\n"
        )
        .as_bytes(),
    );
    let c = printed(&server(&["--print-config", "--config", &f]));
    assert_eq!(c.storage.memtable_size, 8 << 20);

    // the flag wins over the file whichever side of --config it sits
    let f = write(
        &home.0,
        "f.toml",
        format!("[storage]\ndir = \"{esc}\"\nmemtable_size = \"8MiB\"\n").as_bytes(),
    );
    for args in [
        vec!["--print-config", "--memtable-size", "16MiB", "--config", &f],
        vec!["--print-config", "--config", &f, "--memtable-size", "16MiB"],
    ] {
        assert_eq!(
            printed(&server(&args)).storage.memtable_size,
            16 << 20,
            "{args:?}"
        );
    }
    // a flag can fix a bad file value; a bad flag can break a good file
    let bad_file = write(
        &home.0,
        "bad.toml",
        format!("[storage]\ndir = \"{esc}\"\nmemtable_size = 1\n").as_bytes(),
    );
    assert_eq!(
        printed(&server(&[
            "--print-config",
            "--config",
            &bad_file,
            "--memtable-size",
            "1MiB"
        ]))
        .storage
        .memtable_size,
        1 << 20
    );
    let out = server(&["--print-config", "--config", &f, "--memtable-size", "1KiB"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        text(&out.stderr).contains("--memtable-size: storage.memtable_size"),
        "{}",
        text(&out.stderr)
    );

    // a dir with quotes, backslashes, unicode, spaces and '#' round-trips through the binary
    let weird = home.0.join("we\"ir\\d #dir=[x] 日本");
    let w = weird.to_str().unwrap();
    let c = printed(&server(&["--print-config", "--dir", w]));
    assert_eq!(c.storage.dir, w);

    // files the binary must refuse with exit 2 and no panic
    let empty_name = write(&home.0, "empty.toml", b"");
    assert_eq!(
        printed(&server(&[
            "--print-config",
            "--config",
            &empty_name,
            "--dir",
            d
        ]))
        .storage
        .memtable_size,
        4 << 20
    );
    for (name, body) in [
        ("nul.toml", b"[storage]\0\n".to_vec()),
        ("bom-only-bad.toml", b"\xef\xbb\xbf\xef\xbb\xbf\n".to_vec()),
        ("latin1.toml", b"[storage]\ndir = \"caf\xe9\"\n".to_vec()),
        ("utf16.toml", b"\xff\xfe[\0s\0".to_vec()),
        ("exactly-over.toml", vec![b'#'; (1 << 20) + 1]),
    ] {
        let p = write(&home.0, name, &body);
        let out = server(&["--print-config", "--config", &p, "--dir", d]);
        assert_eq!(out.status.code(), Some(2), "{name}: {}", text(&out.stderr));
        assert!(!text(&out.stderr).contains("panicked"), "{name}");
    }
    // exactly 1 MiB is allowed
    let p = write(&home.0, "exact.toml", &vec![b'#'; 1 << 20]);
    printed(&server(&["--print-config", "--config", &p, "--dir", d]));
    // a directory, and an endless device
    let out = server(&["--print-config", "--config", home.s()]);
    assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    if Path::new("/dev/zero").exists() {
        let out = server(&["--print-config", "--config", "/dev/zero"]);
        assert_eq!(out.status.code(), Some(2), "{}", text(&out.stderr));
    }
    assert!(!data.exists());
    assert!(!weird.exists());
}

// ---- the engine honours the config ----

fn engine_cfg(dir: &Dir, extra: &str) -> Config {
    let esc = dir.s().replace('\\', "\\\\").replace('"', "\\\"");
    let c = Config::parse(&format!("[storage]\ndir = \"{esc}\"\n{extra}"), "qa").unwrap();
    c.validate().unwrap();
    c
}

#[test]
fn l0_trigger_is_honoured() {
    let opts = "[compaction]\nlevel_base = \"1TiB\"\n";
    let high = Dir::new("l0-high");
    let db = Engine::open_with_config(
        &std_env(),
        &engine_cfg(&high, &format!("{opts}l0_trigger = 64\nl0_stop = 65\n")),
    )
    .unwrap();
    for i in 0..10 {
        db.put(&format!("k{i}"), "v").unwrap();
        db.flush().unwrap();
    }
    db.wait_for_background();
    assert_eq!(
        db.sstable_count().unwrap(),
        10,
        "l0_trigger = 64 compacted early"
    );
    drop(db);

    let low = Dir::new("l0-low");
    let db = Engine::open_with_config(
        &std_env(),
        &engine_cfg(&low, &format!("{opts}l0_trigger = 2\nl0_stop = 3\n")),
    )
    .unwrap();
    for i in 0..10 {
        db.put(&format!("k{i}"), "v").unwrap();
        db.flush().unwrap();
    }
    db.wait_for_background();
    assert!(
        db.sstable_count().unwrap() < 10,
        "l0_trigger = 2 never compacted"
    );
    assert!(db.stats().unwrap().compactions >= 1);
    for i in 0..10 {
        assert_eq!(db.get(&format!("k{i}")).unwrap().as_deref(), Some("v"));
    }
}

// Reopen with a smaller memtable than the WAL holds: nothing is lost, and
// the next write flushes.
#[test]
fn reopening_with_a_smaller_memtable_keeps_everything() {
    let dir = Dir::new("shrink");
    let v = "v".repeat(1000);
    {
        let db =
            Engine::open_with_config(&std_env(), &engine_cfg(&dir, "memtable_size = \"1MiB\"\n"))
                .unwrap();
        for i in 0..300 {
            db.put(&format!("k{i:04}"), &v).unwrap();
        }
        db.wait_for_background();
        assert_eq!(db.stats().unwrap().flushes, 0);
    }
    {
        let db =
            Engine::open_with_config(&std_env(), &engine_cfg(&dir, "memtable_size = \"64KiB\"\n"))
                .unwrap();
        for i in 0..300 {
            assert_eq!(
                db.get(&format!("k{i:04}")).unwrap().as_deref(),
                Some(v.as_str()),
                "k{i}"
            );
        }
        db.put("after", "x").unwrap();
        db.wait_for_background();
        assert!(
            db.stats().unwrap().flushes >= 1,
            "an over-full replayed memtable never flushed"
        );
    }
    // and back to the default
    let db = Engine::open_with_config(&std_env(), &engine_cfg(&dir, "")).unwrap();
    for i in 0..300 {
        assert_eq!(
            db.get(&format!("k{i:04}")).unwrap().as_deref(),
            Some(v.as_str()),
            "k{i}"
        );
    }
    assert_eq!(db.get("after").unwrap().as_deref(), Some("x"));
}

#[test]
fn open_with_config_refuses_every_invalid_config_without_touching_disk() {
    for extra in [
        "memtable_size = 1\n",
        "[compaction]\nl0_trigger = 1\n",
        "[compaction]\nrate_limit_per_sec = 1\n",
        "[server]\nmax_connections = 0\n", // server settings are validated too
        "[server]\nlisten = \"0.0.0.0:1\"\n",
    ] {
        let dir = Dir::new("refuse");
        let c = Config::parse(
            &format!(
                "[storage]\ndir = \"{}\"\n{extra}",
                dir.s().replace('\\', "\\\\")
            ),
            "qa",
        )
        .unwrap();
        let e = Engine::open_with_config(&std_env(), &c).err().expect(extra);
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{extra}");
        assert!(!dir.0.exists(), "{extra}");
    }
}

#[test]
fn rate_limit_round_trips_to_the_engine() {
    for (spec, want) in [
        ("\"unlimited\"", 0),
        ("65536", 65536),
        ("\"1GiB\"", 1 << 30),
    ] {
        let dir = Dir::new("rate");
        let db = Engine::open_with_config(
            &std_env(),
            &engine_cfg(
                &dir,
                &format!("[compaction]\nrate_limit_per_sec = {spec}\n"),
            ),
        )
        .unwrap();
        assert_eq!(db.compaction_rate(), want, "{spec}");
    }
}
