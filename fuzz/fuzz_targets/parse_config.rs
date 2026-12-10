//! The config file parser (#22) on arbitrary text.
//!
//! Parsing and validating must return errors, never panic. Whatever parses
//! must print (`--print-config`) to text that parses back to the same
//! configuration and prints identically. The input is also tried under each
//! section header, so keys and values get exercised without the fuzzer
//! having to find a header first.
#![no_main]

use libfuzzer_sys::fuzz_target;
use youdaheDB::config::Config;

fn check(src: &str) {
    let Ok(cfg) = Config::parse(src, "fuzz") else {
        return;
    };
    let printed = cfg.to_toml();
    let back = Config::parse(&printed, "printed")
        .unwrap_or_else(|e| panic!("printed config doesn't parse: {e}\n{printed}"));
    assert_eq!(back, cfg, "round trip changed the config\n{printed}");
    assert_eq!(back.to_toml(), printed, "printing isn't stable");
    if cfg.validate().is_ok() {
        cfg.server_config()
            .expect("valid config has a server config");
    }
}

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    check(text);
    for header in ["[storage]\n", "[compaction]\n", "[server]\n"] {
        check(&format!("{header}{text}"));
    }
});
