//! The shape of a statement (#108) must never show a value.
use super::*;

#[test]
fn one_shape_for_the_same_query_with_other_values() {
    for (want, texts) in [
        (
            "SELECT id, name FROM posts WHERE author = ? AND age >= ? ORDER BY created DESC LIMIT ?",
            &[
                "SELECT id, name FROM posts WHERE author = 'ada' AND age >= 4 ORDER BY created DESC LIMIT 10",
                "select id,name from posts where author=?and age>=?order by created desc limit ?;",
                "  SELECT\n id , name FROM posts WHERE author = NULL AND age >= -1.5E+3 ORDER BY created DESC LIMIT 0 ; ",
            ][..],
        ),
        (
            "SELECT * FROM t WHERE a = ?",
            &[
                "SELECT * FROM t WHERE a = ?",
                "SELECT * FROM t WHERE a = ''",
                "SELECT * FROM t WHERE a = 'it''s'",
                "SELECT * FROM t WHERE a = ''''",
                "SELECT * FROM t WHERE a = '''x'''",
                "SELECT * FROM t WHERE a = ' OR b = '",
                "SELECT * FROM t WHERE a = ' LIMIT 5'",
                "SELECT * FROM t WHERE a = '?'",
                "SELECT * FROM t WHERE a = '-- x'",
                "SELECT * FROM t WHERE a = '/* x */'",
                "SELECT * FROM t WHERE a = 'back\\slash\\'",
                "SELECT * FROM t WHERE a = 'two\nlines \0 \u{1F600} é'",
                "SELECT * FROM t WHERE a = \"\"",
                "SELECT * FROM t WHERE a = true",
                "SELECT * FROM t WHERE a = False",
                "SELECT * FROM t WHERE a = 0",
                "SELECT * FROM t WHERE a = -0.5e-3",
                "SELECT * FROM t WHERE a = 123456789012345678901234567890",
            ][..],
        ),
        ("SELECT * FROM t ORDER BY a", &["SELECT * FROM t ORDER BY a ASC"][..]),
        ("SELECT * FROM t", &["SELECT * FROM t"][..]),
        ("SELECT * FROM t LIMIT ?", &["SELECT * FROM t LIMIT 1000"][..]),
        (
            "INSERT INTO t (id, a, b) VALUES (?, ?, ?)",
            &["INSERT INTO t (id,a,b) VALUES ('k','),(',7)", "insert into t(id,a,b)values(?,null,?)"][..],
        ),
        (
            "UPDATE t SET a = ?, b = ? WHERE id = ?",
            &["UPDATE t SET a='x, c = 1', b=TRUE WHERE id='k'", "UPDATE t SET a=?,b=? WHERE id=?"][..],
        ),
        ("DELETE FROM t WHERE id = ?", &["DELETE FROM t WHERE id = 7"][..]),
        (
            "CREATE TABLE IF NOT EXISTS t (id INTEGER, a TEXT)",
            &["create table if not exists t (id integer primary key, a text)"][..],
        ),
        ("CREATE TABLE t (id INT)", &["CREATE TABLE t (id INT)"][..]),
    ] {
        for text in texts {
            // double quotes aren't SQL strings here
            let want = (!text.contains('"')).then(|| want.to_string());
            assert_eq!(shape(text), want, "{text}");
        }
    }
}

#[test]
fn text_that_does_not_parse_has_no_shape() {
    let long = format!("SELECT * FROM t WHERE a = '{}'", "s".repeat(65536));
    let many = format!("SELECT {} FROM t", vec!["a"; 129].join(","));
    let name = format!("SELECT * FROM {}", "t".repeat(65));
    for text in [
        "",
        "secret",
        "SELECT * FROM t WHERE a = 'secret",
        "SELECT * FROM t WHERE a = 'secret''",
        "SELECT * FROM t WHERE a = 'x'secret'",
        "SELECT * FROM t WHERE a = 'x' 'secret'",
        "SELECT * FROM t WHERE a = secret",
        "SELECT * FROM t WHERE a = \"secret\"",
        "SELECT * FROM t WHERE a = $$secret$$",
        "SELECT * FROM t WHERE a = E'\\'secret'",
        "SELECT * FROM t WHERE a = x'5e'",
        "SELECT * FROM t WHERE a = 0x5ec2e7",
        "SELECT * FROM t WHERE a = 1 -- secret",
        "SELECT * FROM t WHERE a = 1--secret",
        "SELECT /* secret */ * FROM t",
        "SELECT * FROM t; secret",
        "SELECT * FROM t WHERE 'secret' = a",
        "SELECT 'secret' FROM t",
        "SELECT * FROM 'secret'",
        "SELECT * FROM t LIMIT 1001",
        "SELECT * FROM t LIMIT 'secret'",
        "INSERT INTO t (id) VALUES ('a', 'secret')",
        "CREATE TABLE t (id secret)",
        "ＳＥＬＥＣＴ * FROM t",
        &long,
        &many,
        &name,
    ] {
        assert_eq!(shape(text), None, "{text:.80}");
    }
}

#[test]
fn a_shape_has_a_largest_size() {
    let name = |i: usize| format!("{i:_>64}");
    let list = |f: &dyn Fn(usize) -> String| (0..128).map(f).collect::<Vec<_>>().join(",");
    for text in [
        format!(
            "INSERT INTO {} ({}) VALUES ({})",
            name(0),
            list(&name),
            list(&|_| "1".into())
        ),
        format!(
            "CREATE TABLE {} ({})",
            name(0),
            list(&|i| name(i) + " BOOLEAN")
        ),
    ] {
        let len = shape(&text).unwrap().len();
        assert!((8192..12288).contains(&len), "{len}");
    }
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
    fn of<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
    fn name(&mut self) -> &'static str {
        // some are words of the language, which are also allowed as names
        self.of(&[
            "a", "b_2", "_c", "Posts", "where", "limit", "NULL", "From", "asc", "x9",
        ])
    }
    fn gap(&mut self) -> &'static str {
        self.of(&[" ", "  ", "\n", "\t ", "\u{a0}"])
    }
    fn value(&mut self) -> String {
        match self.below(4) {
            0 => self.of(&["NULL", "true", "FALSE", "?"]).into(),
            1 => {
                let (sign, digits) = (self.of(&["", "-"]), 1 + self.below(1 << 30));
                let end = self.of(&["", ".25", "e5", "E-7", ".5e+3"]);
                format!("{sign}{digits}{end}")
            }
            _ => {
                let parts: String = (0..self.below(8))
                    .map(|_| {
                        self.of(&[
                            "secret",
                            "''",
                            " ",
                            "?",
                            "\\",
                            "--",
                            "/*",
                            "*/",
                            ";",
                            "\"",
                            " AND b = ",
                            ", ",
                            ")",
                            "é",
                            "\n",
                            "7",
                            " LIMIT ",
                            "\0",
                            "\u{1F600}",
                        ])
                    })
                    .collect();
                format!("'{parts}'")
            }
        }
    }
    /// A statement's pieces, with `None` for each value.
    fn pieces(&mut self) -> Vec<Option<&'static str>> {
        let mut out = vec![];
        let table = self.name();
        let some = 1 + self.below(4);
        match self.below(4) {
            0 => {
                out.extend(["INSERT", "INTO", table, "("].map(Some));
                for i in 0..some {
                    out.extend((i > 0).then_some(Some(",")));
                    out.push(Some(self.name()));
                }
                out.extend([")", "VALUES", "("].map(Some));
                for i in 0..some {
                    out.extend((i > 0).then_some(Some(",")));
                    out.push(None);
                }
                out.push(Some(")"));
            }
            1 => {
                out.extend(["UPDATE", table, "SET"].map(Some));
                for i in 0..some {
                    out.extend((i > 0).then_some(Some(",")));
                    out.extend([Some(self.name()), Some("="), None]);
                }
                out.extend([Some("WHERE"), Some("id"), Some("="), None]);
            }
            2 => out.extend([
                Some("DELETE"),
                Some("FROM"),
                Some(table),
                Some("WHERE"),
                Some("id"),
                Some("="),
                None,
            ]),
            _ => {
                out.extend(["SELECT", "*", "FROM", table].map(Some));
                for i in 0..self.below(4) {
                    let op = self.of(&["=", "<", ">", "<=", ">=", "<>", "!="]);
                    out.push(Some(if i == 0 { "WHERE" } else { "AND" }));
                    out.extend([Some(self.name()), Some(op), None]);
                }
                if self.below(2) == 0 {
                    out.extend(["ORDER", "BY", self.name(), "DESC"].map(Some));
                }
            }
        }
        out
    }
}

/// The words of `text` outside quotes that could be names. A quote inside a
/// string is doubled, so flipping at each quote is right for it too.
fn words_outside_quotes(text: &str) -> Vec<&str> {
    text.split('\'')
        .step_by(2)
        .flat_map(|part| part.split(|c: char| !c.is_ascii_alphanumeric() && c != '_'))
        .filter(|w| w.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'))
        .collect()
}

/// What must hold for any text at all.
fn check_any(text: &str) -> bool {
    let Some(got) = shape(text) else {
        return false;
    };
    let known = words_outside_quotes(text);
    for word in got
        .split(|c: char| " ,()".contains(c))
        .filter(|w| !w.is_empty())
    {
        let ours = ["?", "*", "=", "<", ">", "<=", ">=", "<>", "!="].contains(&word)
            || known
                .iter()
                .any(|k| *k == word || k.to_ascii_uppercase() == word);
        // a keyword may touch the number before it: `a = 5AND b = 6`
        let keyword = ["WHERE", "AND", "ORDER", "BY", "LIMIT", "DESC"].contains(&word);
        assert!(
            ours || keyword,
            "{word:?} of {got:?} isn't a name in {text:?}"
        );
    }
    assert_eq!(shape(&got).as_deref(), Some(got.as_str()), "from {text:?}");
    true
}

#[test]
fn generated_statements_keep_their_names_and_lose_their_values() {
    let mut r = Rng(0x108);
    let (mut broken_parsed, mut broken_refused) = (0, 0);
    for _ in 0..20_000 {
        let pieces = r.pieces();
        let mut text = String::new();
        let mut plain = String::new();
        for piece in &pieces {
            text += r.gap();
            text += &piece.map_or_else(|| r.value(), String::from);
            plain += " ";
            plain += piece.unwrap_or("?");
        }
        let got = shape(&text).unwrap_or_else(|| panic!("no shape for {text:?}"));
        let same = |s: &str| s.replace(' ', "");
        assert_eq!(same(&got), same(&plain), "{text:?}");
        assert!(check_any(&text));

        // the same text, cut short, with a piece missing, or with one added
        let chars: Vec<char> = text.chars().collect();
        let (a, b) = (r.below(chars.len()), r.below(chars.len()));
        let (a, b) = (a.min(b), a.max(b));
        let (head, tail): (String, String) =
            (chars[..a].iter().collect(), chars[b..].iter().collect());
        let odd = r.of(&[
            "'", "''", "\"", "--", "?", "0", "e", ";", ",", "\0", "é", " ",
        ]);
        let whole: String = chars[a..].iter().collect();
        for broken in [
            head.clone(),
            format!("{head}{tail}"),
            format!("{head}{odd}{whole}"),
        ] {
            if check_any(&broken) {
                broken_parsed += 1;
            } else {
                broken_refused += 1;
            }
        }
    }
    // both outcomes were really tried
    assert!(
        broken_parsed > 1000 && broken_refused > 1000,
        "{broken_parsed} {broken_refused}"
    );
}
