//! JSON for documents (#127), std only.
//!
//! Strict RFC 8259: no comments, trailing commas, NaN or leading zeros; a
//! lone surrogate in a `\u` escape and a key repeated within one object are
//! errors. Numbers keep the exact literal they were written as, so `2^63`
//! or `0.1` round-trip without loss, but compare by value: `1`, `1.0` and
//! `1e0` are equal, `-0` equals `0`, and `9 < 10`. [`Value::to_json`] writes
//! the normalized form documents are stored in: no whitespace, object keys
//! in their original order, short string escapes. Parsing it gives back an equal value.

use std::fmt;

/// A JSON value. Objects keep their keys in the order they were written.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

/// A number, kept as its validated literal, compared by exact decimal
/// value (never through `f64`).
#[derive(Clone, Debug)]
pub struct Number(String);

impl PartialEq for Number {
    fn eq(&self, other: &Number) -> bool {
        self.cmp(other) == std::cmp::Ordering::Equal
    }
}

impl Eq for Number {}

impl PartialOrd for Number {
    fn partial_cmp(&self, other: &Number) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Number {
    fn cmp(&self, other: &Number) -> std::cmp::Ordering {
        use std::cmp::Ordering::*;
        let (a, b) = (Decimal::of(&self.0), Decimal::of(&other.0));
        match (a.digits.is_empty(), b.digits.is_empty()) {
            (true, true) => return Equal, // 0 == -0
            (true, false) => return if b.neg { Greater } else { Less },
            (false, true) => return if a.neg { Less } else { Greater },
            _ => {}
        }
        if a.neg != b.neg {
            return if a.neg { Less } else { Greater };
        }
        // same sign: compare magnitudes, then flip for negatives
        let mag = a.exp.cmp(&b.exp).then_with(|| a.digits.cmp(&b.digits));
        if a.neg {
            mag.reverse()
        } else {
            mag
        }
    }
}

// A number as sign, significant digits (no leading or trailing zeros) and
// the position of its first digit: value = 0.<digits> × 10^exp. Zero has no
// digits. Exact: exponents are under 10^18 and mantissas under 2^63 digits.
pub(crate) struct Decimal {
    pub(crate) neg: bool,
    /// ASCII digits, no leading or trailing zeros; empty for zero.
    pub(crate) digits: Vec<u8>,
    pub(crate) exp: i128,
}

impl Decimal {
    pub(crate) fn of(lit: &str) -> Decimal {
        let (neg, rest) = match lit.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, lit),
        };
        let (mant, e) = match rest.find(['e', 'E']) {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, "0"),
        };
        let e: i128 = {
            let (eneg, ed) = match e.as_bytes().first() {
                Some(b'-') => (true, &e[1..]),
                Some(b'+') => (false, &e[1..]),
                _ => (false, e),
            };
            let mut v: i128 = 0;
            // under 10^18 by number_end, so this can't overflow
            for c in ed.bytes() {
                v = v * 10 + i128::from(c - b'0');
            }
            if eneg {
                -v
            } else {
                v
            }
        };
        let (int, frac) = match mant.find('.') {
            Some(i) => (&mant[..i], &mant[i + 1..]),
            None => (mant, ""),
        };
        let all: Vec<u8> = int.bytes().chain(frac.bytes()).collect();
        let lead = all.iter().take_while(|&&c| c == b'0').count();
        let mut digits = all[lead..].to_vec();
        while digits.last() == Some(&b'0') {
            digits.pop();
        }
        let exp = int.len() as i128 - lead as i128 + e;
        Decimal { neg, exp, digits }
    }
}

impl Number {
    /// The literal exactly as written, e.g. `-0.5e3`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The value as an `f64`, which may round for long literals.
    pub fn as_f64(&self) -> f64 {
        self.0.parse().unwrap_or(f64::NAN)
    }

    /// The value as an `i64` if the literal is a plain integer in range.
    pub fn as_i64(&self) -> Option<i64> {
        self.0.parse().ok()
    }

    /// A number from an integer.
    pub fn from_i64(n: i64) -> Number {
        Number(n.to_string())
    }

    /// A number from a literal, if it's valid JSON number syntax.
    pub fn parse(literal: &str) -> Option<Number> {
        let b = literal.as_bytes();
        (number_end(b, 0) == Some(b.len())).then(|| Number(literal.to_string()))
    }
}

/// How much one parse may take on. The defaults bound a document.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Most nested arrays and objects.
    pub max_depth: usize,
    /// Largest input in bytes.
    pub max_bytes: usize,
    /// Most array elements and object members, counted over the whole value.
    pub max_items: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_depth: 64,
            max_bytes: crate::record::MAX_VALUE_LEN,
            max_items: 100_000,
        }
    }
}

/// Why some text isn't acceptable JSON, and the byte where that was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JsonError {
    pub offset: usize,
    pub message: String,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid JSON at byte {}: {}", self.offset, self.message)
    }
}

impl std::error::Error for JsonError {}

/// Parses `text` as one JSON value, with optional whitespace around it.
pub fn parse(text: &str, limits: Limits) -> Result<Value, JsonError> {
    if text.len() > limits.max_bytes {
        return Err(JsonError {
            offset: limits.max_bytes,
            message: format!(
                "{} bytes is over the limit of {}",
                text.len(),
                limits.max_bytes
            ),
        });
    }
    let mut p = Parser {
        b: text.as_bytes(),
        i: 0,
        limits,
        items: 0,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != p.b.len() {
        return Err(p.err("unexpected text after the value"));
    }
    Ok(v)
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
    limits: Limits,
    items: usize,
}

impl Parser<'_> {
    fn err(&self, message: &str) -> JsonError {
        JsonError {
            offset: self.i,
            message: message.to_string(),
        }
    }

    fn ws(&mut self) {
        while let Some(b' ' | b'\t' | b'\n' | b'\r') = self.b.get(self.i) {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        if self.b.get(self.i) == Some(&c) {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn word(&mut self, w: &str, v: Value) -> Result<Value, JsonError> {
        if self.b[self.i..].starts_with(w.as_bytes()) {
            self.i += w.len();
            Ok(v)
        } else {
            Err(self.err("expected a value"))
        }
    }

    fn count(&mut self) -> Result<(), JsonError> {
        self.items += 1;
        if self.items > self.limits.max_items {
            return Err(self.err(&format!(
                "more than {} array elements and object members",
                self.limits.max_items
            )));
        }
        Ok(())
    }

    fn value(&mut self, depth: usize) -> Result<Value, JsonError> {
        match self.b.get(self.i) {
            None => Err(self.err("expected a value, found the end")),
            Some(b'n') => self.word("null", Value::Null),
            Some(b't') => self.word("true", Value::Bool(true)),
            Some(b'f') => self.word("false", Value::Bool(false)),
            Some(b'"') => Ok(Value::String(self.string()?)),
            Some(b'[') => self.array(depth + 1),
            Some(b'{') => self.object(depth + 1),
            Some(b'-' | b'0'..=b'9') => match number_end(self.b, self.i) {
                Some(end) => {
                    // ASCII only, so slicing is safe
                    let lit = std::str::from_utf8(&self.b[self.i..end]).expect("ascii");
                    self.i = end;
                    Ok(Value::Number(Number(lit.to_string())))
                }
                None => Err(self.err("malformed number (or an exponent of more than 18 digits)")),
            },
            Some(_) => Err(self.err("expected a value")),
        }
    }

    fn deeper(&self, depth: usize) -> Result<(), JsonError> {
        if depth > self.limits.max_depth {
            return Err(self.err(&format!(
                "nested deeper than {} levels",
                self.limits.max_depth
            )));
        }
        Ok(())
    }

    fn array(&mut self, depth: usize) -> Result<Value, JsonError> {
        self.deeper(depth)?;
        self.i += 1; // [
        let mut out = Vec::new();
        self.ws();
        if self.eat(b']') {
            return Ok(Value::Array(out));
        }
        loop {
            self.ws();
            self.count()?;
            out.push(self.value(depth)?);
            self.ws();
            if self.eat(b']') {
                return Ok(Value::Array(out));
            }
            if !self.eat(b',') {
                return Err(self.err("expected ',' or ']'"));
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, JsonError> {
        self.deeper(depth)?;
        self.i += 1; // {
        let mut out: Vec<(String, Value)> = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        self.ws();
        if self.eat(b'}') {
            return Ok(Value::Object(out));
        }
        loop {
            self.ws();
            if self.b.get(self.i) != Some(&b'"') {
                return Err(self.err("expected a string key"));
            }
            let at = self.i;
            let key = self.string()?;
            if !seen.insert(key.clone()) {
                return Err(JsonError {
                    offset: at,
                    message: format!("key {key:?} appears twice in one object"),
                });
            }
            self.ws();
            if !self.eat(b':') {
                return Err(self.err("expected ':'"));
            }
            self.ws();
            self.count()?;
            let v = self.value(depth)?;
            out.push((key, v));
            self.ws();
            if self.eat(b'}') {
                return Ok(Value::Object(out));
            }
            if !self.eat(b',') {
                return Err(self.err("expected ',' or '}'"));
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, JsonError> {
        let h = self
            .b
            .get(self.i..self.i + 4)
            .and_then(|h| std::str::from_utf8(h).ok())
            .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .ok_or_else(|| self.err("\\u needs four hex digits"))?;
        self.i += 4;
        Ok(h)
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.i += 1; // opening quote
        let mut out = String::new();
        loop {
            // copy a run of plain bytes at once; the input is valid UTF-8,
            // and quote, backslash and controls are ASCII, so cuts land on
            // character boundaries
            let start = self.i;
            while let Some(&c) = self.b.get(self.i) {
                if c == b'"' || c == b'\\' || c < 0x20 {
                    break;
                }
                self.i += 1;
            }
            out.push_str(std::str::from_utf8(&self.b[start..self.i]).expect("utf-8 input"));
            match self.b.get(self.i) {
                None => return Err(self.err("unterminated string")),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.i += 1;
                    let c = match self.b.get(self.i) {
                        Some(b'"') => '"',
                        Some(b'\\') => '\\',
                        Some(b'/') => '/',
                        Some(b'b') => '\u{8}',
                        Some(b'f') => '\u{c}',
                        Some(b'n') => '\n',
                        Some(b'r') => '\r',
                        Some(b't') => '\t',
                        Some(b'u') => {
                            self.i += 1;
                            let at = self.i - 2;
                            let hi = self.hex4()?;
                            let code = if (0xD800..0xDC00).contains(&hi) {
                                if !(self.eat(b'\\') && self.eat(b'u')) {
                                    return Err(JsonError {
                                        offset: at,
                                        message: "a high surrogate must be followed by a low one"
                                            .into(),
                                    });
                                }
                                let lo = self.hex4()?;
                                if !(0xDC00..0xE000).contains(&lo) {
                                    return Err(JsonError {
                                        offset: at,
                                        message: "a high surrogate must be followed by a low one"
                                            .into(),
                                    });
                                }
                                0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                            } else if (0xDC00..0xE000).contains(&hi) {
                                return Err(JsonError {
                                    offset: at,
                                    message: "a lone low surrogate".into(),
                                });
                            } else {
                                hi
                            };
                            out.push(char::from_u32(code).expect("valid scalar"));
                            continue;
                        }
                        _ => return Err(self.err("unknown escape")),
                    };
                    self.i += 1;
                    out.push(c);
                }
                Some(_) => return Err(self.err("a control character must be escaped")),
            }
        }
    }
}

// The end of a valid number literal starting at `i`, if there is one.
fn number_end(b: &[u8], mut i: usize) -> Option<usize> {
    let digits = |b: &[u8], mut i: usize| {
        let s = i;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        (i > s).then_some(i)
    };
    if b.get(i) == Some(&b'-') {
        i += 1;
    }
    match b.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => i = digits(b, i)?,
        _ => return None,
    }
    if b.get(i) == Some(&b'.') {
        i = digits(b, i + 1)?;
    }
    if let Some(b'e' | b'E') = b.get(i) {
        i += 1;
        if let Some(b'+' | b'-') = b.get(i) {
            i += 1;
        }
        let start = i;
        i = digits(b, i)?;
        // RFC 8259 lets an implementation bound numbers: at most 18
        // significant exponent digits, so comparison stays exact in i128
        let sig = b[start..i].iter().skip_while(|&&c| c == b'0').count();
        if sig > MAX_EXP_DIGITS {
            return None;
        }
    }
    Some(i)
}

/// Most significant digits in a number's exponent: `1e999999999999999999`
/// is fine, `1e1000000000000000000` is not.
pub const MAX_EXP_DIGITS: usize = 18;

impl Value {
    /// The canonical compact text: no whitespace, keys in order, minimal
    /// string escapes, numbers as written.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write(&mut out);
        out
    }

    fn write(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&n.0),
            Value::String(s) => write_string(out, s),
            Value::Array(items) => {
                out.push('[');
                for (k, v) in items.iter().enumerate() {
                    if k > 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            Value::Object(members) => {
                out.push('{');
                for (k, (key, v)) in members.iter().enumerate() {
                    if k > 0 {
                        out.push(',');
                    }
                    write_string(out, key);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }

    /// The member `key` of an object.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(m) => m.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// RFC 7396 merge patch: `patch`'s members replace this object's, a
    /// `null` member removes one, and a non-object patch replaces the whole
    /// value.
    pub fn merge_patch(&mut self, patch: &Value) {
        let Value::Object(pm) = patch else {
            *self = patch.clone();
            return;
        };
        if !matches!(self, Value::Object(_)) {
            *self = Value::Object(Vec::new());
        }
        let Value::Object(target) = self else {
            unreachable!()
        };
        // an index of the target's keys, so a patch costs O((n + m) log n),
        // not O(n * m): a 100k-key patch on a 100k-key document is fast
        let mut index: std::collections::BTreeMap<String, usize> = target
            .iter()
            .enumerate()
            .map(|(i, (k, _))| (k.clone(), i))
            .collect();
        let mut removed = vec![false; target.len()];
        for (key, pv) in pm {
            match (pv, index.get(key).copied()) {
                (Value::Null, Some(i)) => {
                    removed[i] = true;
                    index.remove(key);
                }
                (Value::Null, None) => {}
                (pv, Some(i)) => target[i].1.merge_patch(pv),
                (pv, None) => {
                    let mut v = Value::Null;
                    v.merge_patch(pv);
                    index.insert(key.clone(), target.len());
                    removed.push(false);
                    target.push((key.clone(), v));
                }
            }
        }
        if removed.iter().any(|&r| r) {
            let mut i = 0;
            target.retain(|_| {
                i += 1;
                !removed[i - 1]
            });
        }
    }

    /// How deep the nesting goes (an object or array is 1) and how many
    /// array elements and object members there are in all: what
    /// [`Limits`] bounds when parsing.
    pub fn shape(&self) -> (usize, usize) {
        match self {
            Value::Array(items) => {
                let mut depth = 0;
                let mut count = items.len();
                for v in items {
                    let (d, n) = v.shape();
                    depth = depth.max(d);
                    count += n;
                }
                (depth + 1, count)
            }
            Value::Object(members) => {
                let mut depth = 0;
                let mut count = members.len();
                for (_, v) in members {
                    let (d, n) = v.shape();
                    depth = depth.max(d);
                    count += n;
                }
                (depth + 1, count)
            }
            _ => (0, 0),
        }
    }
}

pub(crate) fn write_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            // C0 and C1 controls, DEL and the Unicode line separators: some
            // log collectors split lines on them, and CSI starts terminal
            // escapes
            c if (c as u32) < 0x20
                || ('\u{7f}'..='\u{9f}').contains(&c)
                || c == '\u{2028}'
                || c == '\u{2029}' =>
            {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests;
