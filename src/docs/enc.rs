//! Order-preserving encoding of JSON scalars for index keys (#128).
//!
//! `enc(a) < enc(b)` exactly when `a < b` in JSON order: null < false <
//! true < numbers (by value) < strings (by UTF-8 bytes). Equal values encode
//! identically (`1`, `1.0` and `1e0`; `0` and `-0`). Every encoding is valid
//! UTF-8 and self-delimiting, so a document id can follow it in a key.
//!
//! Long values are cut: strings after [`MAX_CHARS`] characters, numbers
//! after [`MAX_DIGITS`] significant digits. A cut value sorts after every
//! uncut value with the same prefix and ties with other cut values that
//! share it; queries re-check documents, so a tie only costs a read.

use crate::json::{Decimal, Value};

/// Characters of a string kept in its encoding.
pub const MAX_CHARS: usize = 128;
/// Significant digits of a number kept in its encoding.
pub const MAX_DIGITS: usize = 256;

const NULL: char = 'a';
const FALSE: char = 'b';
const TRUE: char = 'c';
const NUMBER: char = 'd';
const STRING: char = 'e';

/// The encoding and whether it was cut, or `None` for arrays and objects.
pub fn enc(v: &Value) -> Option<(String, bool)> {
    let mut out = String::new();
    let cut = match v {
        Value::Null => {
            out.push(NULL);
            false
        }
        Value::Bool(false) => {
            out.push(FALSE);
            false
        }
        Value::Bool(true) => {
            out.push(TRUE);
            false
        }
        Value::Number(n) => {
            out.push(NUMBER);
            number(&Decimal::of(n.as_str()), &mut out)
        }
        Value::String(s) => {
            out.push(STRING);
            string(s, &mut out)
        }
        Value::Array(_) | Value::Object(_) => return None,
    };
    Some((out, cut))
}

/// The JSON type of an encoding: its first character.
pub fn type_of(enc: &str) -> Option<char> {
    enc.chars().next()
}

/// The smallest string greater than every string starting with `enc`.
/// Every encoding ends in a terminator below `char::MAX`, so bumping the
/// last character is exact.
pub fn after_all(enc: &str) -> String {
    let mut s = enc.to_string();
    let last = s.pop().expect("encodings are never empty");
    s.push(bump(last));
    s
}

/// The first key of a type, and the first key after it.
pub fn type_range(tag: char) -> (String, String) {
    (tag.to_string(), bump(tag).to_string())
}

fn bump(c: char) -> char {
    // never called on a surrogate neighbour or char::MAX: terminators and
    // tags are ASCII
    char::from_u32(c as u32 + 1).expect("ASCII terminator")
}

fn string(s: &str, out: &mut String) -> bool {
    let mut chars = s.chars();
    for c in chars.by_ref().take(MAX_CHARS) {
        match c {
            '\0' => out.push_str("\u{1}\u{1}"),
            '\u{1}' => out.push_str("\u{1}\u{2}"),
            c => out.push(c),
        }
    }
    // cut: above the exact string's `\0` and every escape (`\u{1}\u{1}`,
    // `\u{1}\u{2}`), below any other character
    if chars.next().is_some() {
        out.push_str("\u{1}\u{3}");
        true
    } else {
        out.push('\0');
        false
    }
}

fn number(d: &Decimal, out: &mut String) -> bool {
    if d.digits.is_empty() {
        out.push('2');
        return false;
    }
    // |exp| < 10^18 + 4·10^6 (#127's exponent bound), so this fits a u64
    let biased = (d.exp + (1i128 << 63)) as u64;
    let cut = d.digits.len() > MAX_DIGITS;
    let digits = &d.digits[..d.digits.len().min(MAX_DIGITS)];
    if d.neg {
        out.push('1');
        out.push_str(&format!("{:016x}", u64::MAX - biased));
        for &c in digits {
            out.push(char::from(b'9' - (c - b'0')));
        }
        // a longer magnitude sorts lower: cut `}` below exact `~`, and both
        // above the complemented digits
        out.push(if cut { '}' } else { '~' });
    } else {
        out.push('3');
        out.push_str(&format!("{biased:016x}"));
        out.extend(digits.iter().map(|&c| char::from(c)));
        // cut `\u{1}` above exact `\0`, below every digit
        out.push(if cut { '\u{1}' } else { '\0' });
    }
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{parse, Limits, Number};
    use std::cmp::Ordering;

    fn order(a: &Value, b: &Value) -> Ordering {
        fn rank(v: &Value) -> u8 {
            match v {
                Value::Null => 0,
                Value::Bool(false) => 1,
                Value::Bool(true) => 2,
                Value::Number(_) => 3,
                Value::String(_) => 4,
                _ => 9,
            }
        }
        match (a, b) {
            (Value::Number(x), Value::Number(y)) => x.cmp(y),
            (Value::String(x), Value::String(y)) => x.cmp(y),
            _ => rank(a).cmp(&rank(b)),
        }
    }

    fn e(v: &Value) -> String {
        enc(v).unwrap().0
    }

    fn num(s: &str) -> Value {
        Value::Number(Number::parse(s).unwrap())
    }

    #[test]
    fn equal_numbers_encode_alike() {
        for group in [
            &["1", "1.0", "1e0", "10e-1", "0.1e1"][..],
            &["0", "-0", "0.0", "0e9", "-0.0e-9"],
            &["-25", "-2.5e1", "-250e-1"],
            &["1e999999999999999999", "10e999999999999999998"],
        ] {
            for w in group.windows(2) {
                assert_eq!(e(&num(w[0])), e(&num(w[1])), "{w:?}");
            }
        }
    }

    // a fixed xorshift so the test needs no randomness source
    fn rng(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    fn random_scalar(s: &mut u64) -> Value {
        match rng(s) % 6 {
            0 => Value::Null,
            1 => Value::Bool(rng(s).is_multiple_of(2)),
            2 | 3 => {
                let neg = if rng(s).is_multiple_of(2) { "-" } else { "" };
                let int: String = (0..1 + rng(s) % 4)
                    .map(|_| char::from(b'0' + (rng(s) % 10) as u8))
                    .collect();
                let int = int.trim_start_matches('0');
                let int = if int.is_empty() { "0" } else { int };
                let frac = if rng(s).is_multiple_of(2) {
                    format!(".{}", rng(s) % 1000)
                } else {
                    String::new()
                };
                let exp = match rng(s) % 4 {
                    0 => format!("e{}", rng(s) % 5),
                    1 => format!("e-{}", rng(s) % 5),
                    2 => "e999999999999999999".to_string(),
                    _ => String::new(),
                };
                num(&format!("{neg}{int}{frac}{exp}"))
            }
            _ => {
                let pool = ['\0', '\u{1}', '\u{2}', 'a', 'b', '~', 'é', '\u{10ffff}'];
                let len = rng(s) % 5;
                Value::String((0..len).map(|_| pool[(rng(s) % 8) as usize]).collect())
            }
        }
    }

    #[test]
    fn encoding_order_matches_json_order() {
        let mut s = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..200_000 {
            let (a, b) = (random_scalar(&mut s), random_scalar(&mut s));
            assert_eq!(
                e(&a).cmp(&e(&b)),
                order(&a, &b),
                "{} vs {}",
                a.to_json(),
                b.to_json()
            );
        }
    }

    #[test]
    fn a_fixed_ladder_sorts() {
        let ladder = [
            "null",
            "false",
            "true",
            "-1e999999999999999999",
            "-100",
            "-10.5",
            "-10",
            "-0.55",
            "-0.5",
            "-1e-999999999999999999",
            "0",
            "1e-999999999999999999",
            "0.5",
            "0.55",
            "9",
            "10",
            "1e999999999999999999",
            "\"\"",
            "\"\\u0000\"",
            "\"\\u0000\\u0000\"",
            "\"\\u0001\"",
            "\"\\u0002\"",
            "\"a\"",
            "\"a\\u0000\"",
            "\"a\\u0001\"",
            "\"ab\"",
            "\"\\udbff\\udfff\"",
        ];
        let enc: Vec<String> = ladder
            .iter()
            .map(|t| e(&parse(t, Limits::default()).unwrap()))
            .collect();
        for (i, w) in enc.windows(2).enumerate() {
            assert!(w[0] < w[1], "{} !< {}", ladder[i], ladder[i + 1]);
        }
    }

    #[test]
    fn cut_values_sort_after_their_exact_prefix() {
        let base: String = "x".repeat(MAX_CHARS);
        let exact = Value::String(base.clone());
        let long = Value::String(format!("{base}a"));
        let longer = Value::String(format!("{base}zzzz"));
        let next = Value::String(format!("{}y", &base[..MAX_CHARS - 1]));
        assert!(!enc(&exact).unwrap().1);
        assert!(enc(&long).unwrap().1);
        assert!(e(&exact) < e(&long));
        assert_eq!(e(&long), e(&longer), "cut values tie");
        assert!(e(&long) < e(&next));
        // with a NUL just inside the cut
        let nul = Value::String(format!("{}\0", &base[..MAX_CHARS - 1]));
        assert!(e(&nul) < e(&exact));

        let digits = "7".repeat(MAX_DIGITS);
        for sign in ["", "-"] {
            let exact = num(&format!("{sign}0.{digits}"));
            let long = num(&format!("{sign}0.{digits}1"));
            let longer = num(&format!("{sign}0.{digits}9"));
            assert!(enc(&long).unwrap().1);
            assert_eq!(e(&long), e(&longer));
            let (lo, hi) = if sign.is_empty() {
                (&exact, &long)
            } else {
                (&long, &exact)
            };
            assert!(e(lo) < e(hi), "{sign}");
        }
    }

    #[test]
    fn bounds_cover_exactly_their_prefix() {
        for v in [
            "null",
            "true",
            "-3",
            "0",
            "4.5",
            "\"\"",
            "\"\\udbff\\udfff\"",
        ] {
            let x = e(&parse(v, Limits::default()).unwrap());
            let end = after_all(&x);
            // ids may start with any character, U+10FFFF included
            for id in ["", "a", "\u{10ffff}", "\u{10ffff}\u{10ffff}"] {
                let key = format!("{x}{id}");
                assert!(key >= x && key < end, "{v} {id:?}");
            }
        }
        let (lo, hi) = type_range(NUMBER);
        for v in ["-1e999999999999999999", "0", "1e999999999999999999"] {
            let x = e(&num(v));
            assert!(x >= lo && x < hi);
        }
        assert!(e(&Value::Bool(true)) < lo && e(&Value::String(String::new())) >= hi);
    }

    #[test]
    fn containers_have_no_encoding() {
        assert!(enc(&Value::Array(vec![])).is_none());
        assert!(enc(&Value::Object(vec![])).is_none());
    }
}
