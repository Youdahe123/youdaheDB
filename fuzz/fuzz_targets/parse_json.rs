//! The JSON parser (#127) on arbitrary bytes.
//!
//! Parsing must return errors, never panic, and stay within its limits.
//! Whatever parses must print to normalized text that parses back to an
//! equal value and prints identically. The input is also split in two and
//! applied as a merge patch, which must not panic and must print stably.
#![no_main]

use libfuzzer_sys::fuzz_target;
use youdaheDB::json::{parse, Limits, Value};

fn round_trip(v: &Value, limits: Limits) {
    let text = v.to_json();
    let back = parse(&text, limits)
        .unwrap_or_else(|e| panic!("normalized text doesn't parse: {e}\n{text}"));
    assert_eq!(&back, v, "round trip changed the value\n{text}");
    assert_eq!(back.to_json(), text, "printing isn't stable");
}

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let small = Limits {
        max_depth: 8,
        max_bytes: 4096,
        max_items: 64,
    };
    let _ = parse(text, small);
    let Ok(v) = parse(text, Limits::default()) else {
        return;
    };
    round_trip(&v, Limits::default());
    let mid = text.len() / 2;
    if let (Some(a), Some(b)) = (text.get(..mid), text.get(mid..)) {
        if let (Ok(mut doc), Ok(patch)) = (parse(a, Limits::default()), parse(b, Limits::default()))
        {
            doc.merge_patch(&patch);
            // a merge can hold more than either half: no item or size cap
            let roomy = Limits {
                max_depth: 64,
                max_bytes: usize::MAX,
                max_items: usize::MAX,
            };
            round_trip(&doc, roomy);
        }
    }
});
