use super::*;

fn parse(src: &str) -> Result<Config, ConfigError> {
    Config::parse(src, "t.toml")
}

fn parse_err(src: &str) -> ConfigError {
    parse(src).expect_err(src)
}

fn invalid(src: &str) -> ConfigError {
    parse(src).expect(src).validate().expect_err(src)
}

#[test]
fn defaults_validate_and_match_the_engine_and_server_defaults() {
    let d = Config::default();
    d.validate().unwrap();
    assert_eq!(d.lsm_options(), crate::lsm::Options::default());
    let s = d.server_config().unwrap();
    let want = ServerConfig::default();
    assert_eq!(s.listen, want.listen);
    assert_eq!(s.max_connections, want.max_connections);
    assert_eq!(s.memory_budget, want.memory_budget);
    assert_eq!(s.allow_plaintext_remote, want.allow_plaintext_remote);
    assert_eq!(
        (
            s.handshake_timeout,
            s.idle_timeout,
            s.frame_timeout,
            s.write_timeout
        ),
        (
            want.handshake_timeout,
            want.idle_timeout,
            want.frame_timeout,
            want.write_timeout
        )
    );
}

#[test]
fn empty_and_comment_only_files_are_the_defaults() {
    for src in [
        "",
        "\n\n",
        "# nothing\n  # indented\n\t\n",
        "[storage]\n[server]\n",
    ] {
        assert_eq!(parse(src).unwrap(), Config::default(), "{src:?}");
    }
}

#[test]
fn every_value_kind_and_unit_parses() {
    let c = parse(
        "[storage]\n\
         dir = \"/var/lib/y db\" # trailing comment\n\
         memtable_size = 1_048_576\n\
         [compaction]\n\
         l0_trigger = 8\n\
         l0_stop = 20\n\
         level_base = \"1GiB\"\n\
         level_multiplier = 8\n\
         table_target = \"512 KiB\"\n\
         rate_limit_per_sec = \"32MiB\"\n\
         [server]\n\
         listen = \"localhost:9000\"\n\
         allow_plaintext_remote = true\n\
         max_connections = 64\n\
         memory_budget = \"2GiB\"\n\
         handshake_timeout = \"1500ms\"\n\
         idle_timeout = \"5m\"\n\
         frame_timeout = \"1h\"\n\
         write_timeout = \"7s\"\n",
    )
    .unwrap();
    c.validate().unwrap();
    assert_eq!(c.storage.dir, "/var/lib/y db");
    assert_eq!(c.storage.memtable_size, 1 << 20);
    assert_eq!(c.compaction.level_base, 1 << 30);
    assert_eq!(c.compaction.table_target, 512 << 10);
    assert_eq!(c.compaction.rate_limit_per_sec, 32 << 20);
    assert_eq!(
        c.server_config().unwrap().listen,
        "127.0.0.1:9000".parse().unwrap()
    );
    assert!(c.server.allow_plaintext_remote);
    assert_eq!(c.server.memory_budget, 2 << 30);
    assert_eq!(c.server.handshake_timeout, Duration::from_millis(1500));
    assert_eq!(c.server.idle_timeout, Duration::from_secs(300));
    assert_eq!(c.server.frame_timeout, Duration::from_secs(3600));
    assert_eq!(c.server.write_timeout, Duration::from_secs(7));
    assert_eq!(parse(&c.to_toml()).unwrap(), c);
}

#[test]
fn print_config_reads_back_the_same_and_lists_every_key() {
    let d = Config::default();
    let text = d.to_toml();
    assert_eq!(parse(&text).unwrap(), d);
    for k in KEYS {
        assert!(
            text.contains(&format!("\n{} = ", k.name)),
            "{}.{} missing from to_toml",
            k.section,
            k.name
        );
    }
    // byte-exact: printing what was read back prints the same text
    assert_eq!(parse(&text).unwrap().to_toml(), text);
    let mut odd = d.clone();
    odd.storage.dir = "a\"b\\c\td\ne ü".into();
    odd.storage.memtable_size = 100_000; // not a whole KiB
    odd.compaction.rate_limit_per_sec = 3 << 40;
    odd.server.idle_timeout = Duration::from_millis(90_500);
    assert_eq!(parse(&odd.to_toml()).unwrap(), odd);
}

#[test]
fn keys_set_and_get_agree() {
    // every key in KEYS is handled by set and get (they'd panic otherwise),
    // and set(get(x)) is x
    let d = Config::default();
    for k in KEYS {
        let line = format!("[{}]\n{} = {}\n", k.section, k.name, d.get(k));
        assert_eq!(parse(&line).unwrap(), d, "{line}");
    }
}

#[test]
fn crlf_bom_and_no_trailing_newline() {
    let c = parse("\u{feff}[storage]\r\nmemtable_size = \"8MiB\"\r\ndir = \"x\"").unwrap();
    assert_eq!(c.storage.memtable_size, 8 << 20);
    assert_eq!(c.storage.dir, "x");
}

#[test]
fn errors_name_the_line_and_key() {
    let e = parse_err("[storage]\n\n# c\ndir = \"x\"\nmemtable_sise = 5\n");
    assert_eq!(e.at.as_deref(), Some("t.toml:5"));
    assert_eq!(e.key.as_deref(), Some("storage.memtable_sise"));
    assert!(e.msg.contains("memtable_size"), "{e}");

    let e = parse_err("[storage]\ndir = \"a\"\n\ndir = \"b\"\n");
    assert_eq!(e.at.as_deref(), Some("t.toml:4"));
    assert!(e.msg.contains("line 2"), "{e}");

    let e = parse_err("[compaction]\nl0_trigger = \"4\"\n");
    assert_eq!(
        e.to_string(),
        "t.toml:2: compaction.l0_trigger: expected an integer, found the string \"4\""
    );

    let e = invalid("[compaction]\nl0_trigger = 4\nl0_stop = 3\n");
    assert_eq!(
        e.to_string(),
        "t.toml:3: compaction.l0_stop = 3: must be greater than compaction.l0_trigger (4)"
    );
}

#[test]
fn syntax_toml_has_but_this_subset_rejects() {
    for (src, want) in [
        ("dir = \"x\"\n", "belongs in a section"),
        ("[nope]\n", "unknown section"),
        ("[storage]\n[storage]\n", "appears twice"),
        ("[[storage]]\n", "arrays of tables"),
        ("[storage.x]\n", "dotted"),
        ("[storage\n", "missing its ']'"),
        ("[storage] x\n", "after the section header"),
        ("[storage]\na.b = 1\n", "dotted"),
        ("[storage]\n\"dir\" = \"x\"\n", "quoted"),
        ("[storage]\ndir\n", "key = value"),
        ("[storage]\ndir =\n", "missing a value"),
        ("[storage]\ndir = # c\n", "missing a value"),
        ("[storage]\ndir = 'x'\n", "use double quotes"),
        ("[storage]\ndir = \"\"\"x\"\"\"\n", "multi-line"),
        ("[storage]\ndir = \"x\n", "closing"),
        ("[storage]\ndir = \"x\" y\n", "after the value"),
        ("[storage]\ndir = \"\\u0041\"\n", "unsupported escape"),
        ("[storage]\ndir = \"\\r\"\n", "unsupported escape"),
        ("[storage]\ndir = \"a\u{1}b\"\n", "control character"),
        ("[storage]\ndir = \"a\rb\"\n", "control character"),
        ("[storage]\ndir = \"a\u{7f}\"\n", "control character"),
        ("[storage]\ndir = [\"x\"]\n", "arrays"),
        ("[storage]\ndir = {a = 1}\n", "inline tables"),
        ("[storage]\ndir = x\n", "expected a value"),
        ("[storage]\ndir = 5\n", "expected a \"string\""),
        ("[storage]\nmemtable_size = 1.5\n", "floats"),
        ("[storage]\nmemtable_size = 1e6\n", "floats"),
        ("[storage]\nmemtable_size = -1\n", "negative"),
        ("[storage]\nmemtable_size = +1\n", "without a sign"),
        ("[storage]\nmemtable_size = 0x10\n", "decimal"),
        ("[storage]\nmemtable_size = 0o10\n", "decimal"),
        ("[storage]\nmemtable_size = 010\n", "leading zeros"),
        ("[storage]\nmemtable_size = _1\n", "expected a value"),
        ("[storage]\nmemtable_size = 1_\n", "between two digits"),
        ("[storage]\nmemtable_size = 1__0\n", "between two digits"),
        ("[storage]\nmemtable_size = 4MiB\n", "in quotes"),
        (
            "[storage]\nmemtable_size = 18446744073709551616\n",
            "too large",
        ),
        ("[storage]\nmemtable_size = \"99999999TiB\"\n", "too large"),
        ("[storage]\nmemtable_size = \"4MB\"\n", "ambiguous"),
        ("[storage]\nmemtable_size = \"4 kB\"\n", "ambiguous"),
        ("[storage]\nmemtable_size = \"4 mib\"\n", "units"),
        (
            "[storage]\nmemtable_size = \"MiB\"\n",
            "expected an integer",
        ),
        ("[storage]\nmemtable_size = \"-4MiB\"\n", "negative"),
        ("[storage]\nmemtable_size = true\n", "expected a size"),
        ("[server]\nidle_timeout = 10\n", "needs a unit"),
        ("[server]\nidle_timeout = \"10\"\n", "units ms, s, m, h"),
        ("[server]\nidle_timeout = \"10sec\"\n", "units ms, s, m, h"),
        (
            "[server]\nidle_timeout = \"99999999999999999h\"\n",
            "too long",
        ),
        (
            "[server]\nallow_plaintext_remote = \"true\"\n",
            "true or false",
        ),
        (
            "[server]\nallow_plaintext_remote = yes\n",
            "expected a value",
        ),
        (
            "[compaction]\nrate_limit_per_sec = \"none\"\n",
            "expected a size",
        ),
    ] {
        let e = parse_err(src);
        assert!(
            e.to_string().contains(want),
            "{src:?}: {e} (wanted {want:?})"
        );
        assert!(e.at.as_deref().unwrap().starts_with("t.toml:"), "{src:?}");
    }
}

#[test]
fn hash_inside_a_string_is_not_a_comment() {
    let c = parse("[storage]\ndir = \"a#b\" # c\n").unwrap();
    assert_eq!(c.storage.dir, "a#b");
}

// One test per rule, at its edge: the last value that passes and the first
// that fails.
#[test]
fn every_range_at_its_boundary() {
    let kib = 1u64 << 10;
    let mib = 1u64 << 20;
    let gib = 1u64 << 30;
    let tib = 1u64 << 40;
    let min_budget = 2 * MAX_RESPONSE_FRAME as u64 + mib;
    for (sec, key, ok, bad, rest) in [
        ("storage", "memtable_size", 64 * kib, 64 * kib - 1, ""),
        ("storage", "memtable_size", 256 * mib, 256 * mib + 1, ""),
        ("compaction", "l0_trigger", 2, 1, ""),
        ("compaction", "l0_trigger", 64, 65, "l0_stop = 100\n"),
        ("compaction", "l0_stop", 5, 4, "l0_trigger = 4\n"),
        ("compaction", "l0_stop", 256, 257, ""),
        (
            "compaction",
            "level_base",
            mib,
            mib - 1,
            "table_target = 65536\n",
        ),
        ("compaction", "level_base", tib, tib + 1, ""),
        ("compaction", "level_multiplier", 2, 1, ""),
        ("compaction", "level_multiplier", 100, 101, ""),
        ("compaction", "table_target", 64 * kib, 64 * kib - 1, ""),
        (
            "compaction",
            "table_target",
            10 * mib,
            10 * mib + 1,
            "level_base = 10485760\n",
        ),
        (
            "compaction",
            "rate_limit_per_sec",
            64 * kib,
            64 * kib - 1,
            "",
        ),
        ("server", "max_connections", 1, 0, ""),
        ("server", "max_connections", 8192, 8193, ""),
        ("server", "memory_budget", min_budget, min_budget - 1, ""),
        ("server", "memory_budget", 64 * gib, 64 * gib + 1, ""),
    ] {
        let src = |v: u64| format!("[{sec}]\n{rest}{key} = {v}\n");
        parse(&src(ok))
            .unwrap()
            .validate()
            .unwrap_or_else(|e| panic!("{sec}.{key} = {ok} should pass: {e}"));
        let e = invalid(&src(bad));
        assert!(
            e.key
                .as_deref()
                .unwrap()
                .starts_with(&format!("{sec}.{key} = ")),
            "{sec}.{key} = {bad}: {e}"
        );
    }
    assert_eq!(
        parse("[compaction]\nrate_limit_per_sec = 0\n")
            .unwrap()
            .compaction
            .rate_limit_per_sec,
        0
    );
    for t in [
        "handshake_timeout",
        "idle_timeout",
        "frame_timeout",
        "write_timeout",
    ] {
        for ok in ["\"1s\"", "\"24h\"", "\"1000ms\""] {
            parse(&format!("[server]\n{t} = {ok}\n"))
                .unwrap()
                .validate()
                .unwrap();
        }
        for bad in ["\"999ms\"", "\"0s\"", "\"1441m\""] {
            let e = invalid(&format!("[server]\n{t} = {bad}\n"));
            assert!(e.to_string().contains("between 1s and 24h"), "{e}");
        }
    }
    let e = invalid("[storage]\ndir = \"\"\n");
    assert!(e.to_string().contains("must not be empty"), "{e}");
}

#[test]
fn listen_rules_match_the_servers() {
    for (addr, ok) in [
        ("127.0.0.1:0", true),
        ("127.9.9.9:7878", true),
        ("[::1]:7878", true),
        ("[::ffff:127.0.0.1]:7878", true),
        ("localhost:7878", true),
        ("0.0.0.0:7878", false),
        ("10.0.0.1:7878", false),
        ("[::]:7878", false),
        ("[::ffff:10.0.0.1]:7878", false),
    ] {
        let c = parse(&format!("[server]\nlisten = \"{addr}\"\n")).unwrap();
        assert_eq!(c.validate().is_ok(), ok, "{addr}");
        // the server's own check says the same
        assert_eq!(is_loopback_addr(&parse_listen(addr).unwrap()), ok, "{addr}");
        let mut open = c.clone();
        open.server.allow_plaintext_remote = true;
        open.validate().unwrap();
    }
    for bad in [
        "7878",
        "127.0.0.1",
        "localhost",
        "localhost:99999",
        "example.com:7878",
        "[::1:7878",
    ] {
        let e = invalid(&format!("[server]\nlisten = \"{bad}\"\n"));
        assert!(e.to_string().contains("must be IP:PORT"), "{bad}: {e}");
    }
    // listen is printed as written, not resolved
    let c = parse("[server]\nlisten = \"localhost:7878\"\n").unwrap();
    assert!(c.to_toml().contains("listen = \"localhost:7878\""));
}

#[test]
fn flags_override_the_file_and_report_themselves() {
    let mut c =
        parse("[storage]\nmemtable_size = \"8MiB\"\n[server]\nmax_connections = 10\n").unwrap();
    c.set_flag("storage.memtable_size", "16MiB", "--memtable-size")
        .unwrap();
    c.set_flag("server.max_connections", "20", "--max-connections")
        .unwrap();
    c.set_flag(
        "compaction.rate_limit_per_sec",
        "unlimited",
        "--compaction-rate",
    )
    .unwrap();
    c.set_flag(
        "server.allow_plaintext_remote",
        "true",
        "--allow-plaintext-remote",
    )
    .unwrap();
    assert_eq!(c.storage.memtable_size, 16 << 20);
    assert_eq!(c.server.max_connections, 20);
    assert!(c.server.allow_plaintext_remote);
    c.set_flag("storage.memtable_size", "1048576", "--memtable-size")
        .unwrap();
    assert_eq!(c.storage.memtable_size, 1 << 20);

    c.set_flag("server.max_connections", "0", "--max-connections")
        .unwrap();
    let e = c.validate().unwrap_err();
    assert_eq!(
        e.to_string(),
        "--max-connections: server.max_connections = 0: must be between 1 and 8192"
    );
    let e = c
        .set_flag("server.max_connections", "lots", "--max-connections")
        .unwrap_err();
    assert!(
        e.to_string()
            .starts_with("--max-connections: server.max_connections: "),
        "{e}"
    );
    assert!(c.set_flag("server.nope", "1", "--nope").is_err());

    let e = Config::default();
    let mut d = e.clone();
    d.compaction.l0_trigger = 1;
    assert!(d
        .validate()
        .unwrap_err()
        .to_string()
        .starts_with("default: "));
}

#[test]
fn validated_config_never_hits_the_engines_clamps() {
    // lsm::open quietly raises some values; validation must reject them first,
    // so the engine runs with exactly what the config says
    let c = parse(
        "[storage]\nmemtable_size = \"64KiB\"\n[compaction]\nl0_trigger = 2\nl0_stop = 3\n\
         level_multiplier = 2\ntable_target = \"64KiB\"\nlevel_base = \"1MiB\"\n",
    )
    .unwrap();
    c.validate().unwrap();
    let env: crate::env::EnvRef = std::sync::Arc::new(crate::env::MemEnv::new(22));
    let tree = crate::lsm::LsmTree::open_with_env(&env, "/db", c.lsm_options()).unwrap();
    assert_eq!(tree.options(), c.lsm_options());
}

#[test]
fn help_lists_every_key_with_its_default() {
    let h = Config::help();
    for k in KEYS {
        assert!(h.contains(&format!("{}.{} = ", k.section, k.name)));
    }
    assert!(h.contains("storage.memtable_size = \"4MiB\""));
}
