use super::*;

fn p(s: &str) -> Result<Value, JsonError> {
    parse(s, Limits::default())
}

#[test]
fn accepts_valid_json() {
    for s in [
        "null",
        "true",
        "false",
        "0",
        "-0",
        "1.5",
        "-12e+3",
        "1E-2",
        "\"\"",
        "[]",
        "{}",
        " [1, \"a\", {\"b\": null}] ",
        "\"\\u00e9\\ud83d\\ude00\\n\\/\"",
        "{\"a\":{\"b\":[[]]}}",
        "123456789012345678901234567890",
    ] {
        p(s).unwrap_or_else(|e| panic!("{s:?}: {e}"));
    }
}

#[test]
fn rejects_invalid_json() {
    for s in [
        "",
        " ",
        "nul",
        "tru",
        "01",
        "-",
        "1.",
        ".5",
        "1e",
        "+1",
        "NaN",
        "Infinity",
        "[1,]",
        "{\"a\":1,}",
        "[1 2]",
        "{\"a\" 1}",
        "{a:1}",
        "'x'",
        "\"abc",
        "\"\\x\"",
        "\"\\u12\"",
        "\"\\ud800\"",
        "\"\\udc00\"",
        "\"\\ud800\\u0041\"",
        "\"tab\there\"",
        "[1] 2",
        "// c\n1",
        "{\"a\":1,\"a\":2}",
        "\u{feff}1",
    ] {
        assert!(p(s).is_err(), "{s:?} should be rejected");
    }
}

#[test]
fn errors_name_the_offset() {
    let e = p("[1, 2, x]").unwrap_err();
    assert_eq!(e.offset, 7);
    assert!(e.to_string().contains("byte 7"), "{e}");
    let e = p("{\"k\":1,\"k\":2}").unwrap_err();
    assert!(e.message.contains("twice"), "{e}");
}

#[test]
fn limits_are_enforced() {
    let deep = |n| "[".repeat(n) + &"]".repeat(n);
    assert!(p(&deep(64)).is_ok());
    assert!(p(&deep(65)).is_err());
    let l = Limits {
        max_items: 3,
        ..Limits::default()
    };
    assert!(parse("[1,2,3]", l).is_ok());
    assert!(
        parse("[1,[2,3]]", l).is_err(),
        "items count across the whole value"
    );
    let l = Limits {
        max_bytes: 4,
        ..Limits::default()
    };
    assert!(parse("1234", l).is_ok());
    assert!(parse("12345", l).is_err());
    // a deep input fails fast, not by stack overflow
    assert!(p(&deep(100_000)).is_err());
}

#[test]
fn normalized_form_round_trips() {
    let v =
        p(" { \"b\" : [ 1 , 2.50 , -0 ] , \"a\" : \"x\\ty\\u0001\\b\\f\\\"\\\\\\/\" } ").unwrap();
    let t = v.to_json();
    assert_eq!(t, r#"{"b":[1,2.50,-0],"a":"x\ty\u0001\b\f\"\\/"}"#);
    assert_eq!(p(&t).unwrap(), v);
    assert_eq!(p(&t).unwrap().to_json(), t, "idempotent");
}

#[test]
fn short_escapes_keep_normalized_text_small() {
    let doc = format!("\"{}\"", "\\n".repeat(1000));
    let v = p(&doc).unwrap();
    assert_eq!(v.to_json().len(), doc.len());
}

#[test]
fn numbers_compare_by_value() {
    let n = |s: &str| Number::parse(s).unwrap();
    assert_eq!(n("1"), n("1.0"));
    assert_eq!(n("1"), n("1e0"));
    assert_eq!(n("100"), n("1e2"));
    assert_eq!(n("0.05"), n("5e-2"));
    assert_eq!(n("-0"), n("0"));
    assert_eq!(n("0.000"), n("0e10"));
    assert!(n("9") < n("10"));
    assert!(n("-10") < n("-9"));
    assert!(n("-1") < n("0"));
    assert!(n("0") < n("0.0001"));
    // exponents up to 18 significant digits, compared exactly
    assert!(n("1e999999999999999999") > n("1e300"));
    assert!(n("1e999999999999999999") > n("9e999999999999999998"));
    assert!(Number::parse("1e1000000000000000000").is_none());
    assert!(n("123456789012345678901234567890") > n("123456789012345678901234567889"));
    assert_eq!(n("2.5").as_str(), "2.5", "the literal is kept");
    assert!(Number::parse("01").is_none());
    assert_eq!(Number::from_i64(-7).as_i64(), Some(-7));
}

#[test]
fn merge_patch_follows_rfc_7396() {
    // RFC 7396 Appendix A
    let cases = [
        (r#"{"a":"b"}"#, r#"{"a":"c"}"#, r#"{"a":"c"}"#),
        (r#"{"a":"b"}"#, r#"{"b":"c"}"#, r#"{"a":"b","b":"c"}"#),
        (r#"{"a":"b"}"#, r#"{"a":null}"#, r#"{}"#),
        (r#"{"a":"b","b":"c"}"#, r#"{"a":null}"#, r#"{"b":"c"}"#),
        (r#"{"a":["b"]}"#, r#"{"a":"c"}"#, r#"{"a":"c"}"#),
        (r#"{"a":"c"}"#, r#"{"a":["b"]}"#, r#"{"a":["b"]}"#),
        (
            r#"{"a":{"b":"c"}}"#,
            r#"{"a":{"b":"d","c":null}}"#,
            r#"{"a":{"b":"d"}}"#,
        ),
        (r#"{"a":[{"b":"c"}]}"#, r#"{"a":[1]}"#, r#"{"a":[1]}"#),
        (r#"["a","b"]"#, r#"["c","d"]"#, r#"["c","d"]"#),
        (r#"{"a":"b"}"#, r#"["c"]"#, r#"["c"]"#),
        (r#"{"a":"foo"}"#, "null", "null"),
        (r#"{"a":"foo"}"#, r#""bar""#, r#""bar""#),
        (r#"{"e":null}"#, r#"{"a":1}"#, r#"{"e":null,"a":1}"#),
        (r#"[1,2]"#, r#"{"a":"b","c":null}"#, r#"{"a":"b"}"#),
        (
            r#"{}"#,
            r#"{"a":{"bb":{"ccc":null}}}"#,
            r#"{"a":{"bb":{}}}"#,
        ),
    ];
    for (target, patch, want) in cases {
        let mut t = p(target).unwrap();
        t.merge_patch(&p(patch).unwrap());
        assert_eq!(t.to_json(), want, "{target} + {patch}");
    }
}

// a small generator for round-trip checks
fn rng(s: &mut u64) -> u64 {
    *s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn gen(r: &mut u64, depth: usize) -> Value {
    let pick = rng(r) % if depth > 4 { 5 } else { 7 };
    match pick {
        0 => Value::Null,
        1 => Value::Bool(rng(r).is_multiple_of(2)),
        2 => {
            let lits = [
                "0",
                "-0",
                "1",
                "-12",
                "3.25",
                "1e9",
                "-2.5E-7",
                "18446744073709551616",
            ];
            Value::Number(Number::parse(lits[(rng(r) % lits.len() as u64) as usize]).unwrap())
        }
        3 | 4 => {
            let chars = [
                'a', 'é', '😀', '"', '\\', '\n', '\u{1}', '\u{7f}', '/', '\u{2028}',
            ];
            Value::String(
                (0..rng(r) % 6)
                    .map(|_| chars[(rng(r) % chars.len() as u64) as usize])
                    .collect(),
            )
        }
        5 => Value::Array((0..rng(r) % 4).map(|_| gen(r, depth + 1)).collect()),
        _ => Value::Object(
            (0..rng(r) % 4)
                .map(|k| (format!("k{k}"), gen(r, depth + 1)))
                .collect(),
        ),
    }
}

#[test]
fn random_values_round_trip() {
    let mut r = 7;
    for _ in 0..10_000 {
        let v = gen(&mut r, 0);
        let t = v.to_json();
        assert_eq!(p(&t).unwrap_or_else(|e| panic!("{t}: {e}")), v, "{t}");
    }
}
