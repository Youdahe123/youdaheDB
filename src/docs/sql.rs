//! A single-statement SQL dialect over document collections.
//! The document id is exposed as the virtual primary key "id".
use super::*;
use crate::json::Number;
use std::cmp::Ordering;

type Result<T> = std::result::Result<T, String>;
fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}
/// A parsed name or value and the byte offset where its token starts in the
/// statement, so an error found after parsing can still point at it.
#[derive(Debug)]
struct At<T> {
    v: T,
    at: usize,
}
type Fields = Vec<(At<String>, At<Value>)>;

/// `msg` with the position of byte `at`, which must be a token start. Lines
/// and columns count from 1; a column is one Unicode character.
fn error_at(text: &str, at: usize, msg: impl std::fmt::Display) -> String {
    let before = &text[..at];
    format!(
        "line {}, column {}: {msg}",
        before.matches('\n').count() + 1,
        before.rsplit('\n').next().unwrap_or("").chars().count() + 1
    )
}

#[derive(Debug)]
pub struct Statement {
    table: At<String>,
    action: Action,
}
#[derive(Debug)]
enum Action {
    Create(Vec<(At<String>, String)>, bool),
    Insert(Fields),
    Update(At<Value>, Fields),
    Delete(At<Value>),
    Select {
        cols: Vec<At<String>>,
        conditions: Vec<(At<String>, String, At<Value>)>,
        order: Option<(At<String>, bool)>,
        /// `None` when the statement has no LIMIT.
        limit: Option<usize>,
    },
}

struct Parser<'a> {
    text: &'a str,
    pos: usize,
    /// `None` when only the statement's form matters ([`shape`]): each `?`
    /// then reads as 0, which is accepted wherever a value is.
    params: Option<std::slice::Iter<'a, Value>>,
}
impl Parser<'_> {
    fn skip(&mut self) {
        self.pos = self.text.len() - self.text[self.pos..].trim_start().len();
    }
    fn error(&self, expected: &str) -> String {
        self.error_at(self.pos, expected)
    }
    /// For a check made after its token was consumed.
    fn error_at(&self, at: usize, expected: &str) -> String {
        error_at(self.text, at, format_args!("expected {expected}"))
    }
    fn eat(&mut self, s: &str) -> bool {
        self.skip();
        let rem = &self.text[self.pos..];
        if !rem
            .get(..s.len())
            .is_some_and(|x| x.eq_ignore_ascii_case(s))
        {
            return false;
        }
        if s.as_bytes()[0].is_ascii_alphabetic()
            && rem
                .as_bytes()
                .get(s.len())
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
        {
            return false;
        }
        self.pos += s.len();
        true
    }
    fn need(&mut self, s: &str) -> Result<()> {
        if self.eat(s) {
            Ok(())
        } else {
            Err(self.error(s))
        }
    }
    fn name(&mut self) -> Result<At<String>> {
        self.skip();
        let start = self.pos;
        let word = &self.text[start..];
        if !word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            return Err(self.error("identifier"));
        }
        self.pos += word
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_')
            .count();
        if self.pos - start > 64 {
            return Err(self.error_at(start, "identifier up to 64 bytes"));
        }
        Ok(At {
            v: self.text[start..self.pos].into(),
            at: start,
        })
    }
    fn value(&mut self) -> Result<At<Value>> {
        self.skip();
        let at = self.pos;
        Ok(At {
            v: self.literal(at)?,
            at,
        })
    }
    fn literal(&mut self, at: usize) -> Result<Value> {
        if self.eat("?") {
            let value = match &mut self.params {
                Some(params) => params.next().cloned(),
                None => Number::parse("0").map(Value::Number),
            };
            return value.ok_or_else(|| self.error_at(at, "parameter"));
        }
        if self.eat("NULL") {
            return Ok(Value::Null);
        }
        if self.eat("TRUE") {
            return Ok(Value::Bool(true));
        }
        if self.eat("FALSE") {
            return Ok(Value::Bool(false));
        }
        if self.eat("'") {
            let mut s = String::new();
            loop {
                let tail = &self.text[self.pos..];
                let Some(n) = tail.find('\'') else {
                    return Err(self.error_at(at, "closing quote"));
                };
                s.push_str(&tail[..n]);
                self.pos += n + 1;
                if !self.text[self.pos..].starts_with('\'') {
                    return Ok(Value::String(s));
                }
                s.push('\'');
                self.pos += 1;
            }
        }
        let n = self.text[self.pos..]
            .bytes()
            .take_while(|c| c.is_ascii_digit() || b"eE+-.".contains(c))
            .count();
        let v = Number::parse(&self.text[self.pos..self.pos + n])
            .ok_or_else(|| self.error("literal or ?"))?;
        self.pos += n;
        Ok(Value::Number(v))
    }
    fn key(&mut self) -> Result<At<Value>> {
        self.need("WHERE")?;
        self.need("id")?;
        self.need("=")?;
        self.value()
    }
    fn list<T>(&mut self, mut f: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![f(self)?];
        while self.eat(",") {
            if items.len() >= 128 {
                self.skip();
                return Err(self.error("at most 128 items"));
            }
            items.push(f(self)?);
        }
        Ok(items)
    }
    fn statement(&mut self) -> Result<Statement> {
        let table;
        let action = if self.eat("CREATE") {
            self.need("TABLE")?;
            let conditional = self.eat("IF");
            if conditional {
                self.need("NOT")?;
                self.need("EXISTS")?;
            }
            table = self.name()?;
            self.need("(")?;
            let fields = self.list(|p| {
                let name = p.name()?;
                let At { v: kind, at } = p.name()?;
                let kind = kind.to_ascii_uppercase();
                if !matches!(
                    kind.as_str(),
                    "TEXT" | "INTEGER" | "INT" | "REAL" | "BOOLEAN" | "JSON"
                ) {
                    return Err(p.error_at(at, "TEXT, INTEGER, REAL, BOOLEAN or JSON"));
                }
                if p.eat("PRIMARY") {
                    p.need("KEY")?;
                    if name.v != "id" {
                        return Err(p.error_at(name.at, "id as primary key"));
                    }
                }
                Ok((name, kind))
            })?;
            self.need(")")?;
            Action::Create(fields, conditional)
        } else if self.eat("INSERT") {
            self.need("INTO")?;
            table = self.name()?;
            self.need("(")?;
            let names = self.list(Self::name)?;
            self.need(")")?;
            self.need("VALUES")?;
            self.need("(")?;
            let values = self.list(Self::value)?;
            self.need(")")?;
            // point at the first value without a column, or the reverse
            let odd = match names.get(values.len()) {
                Some(name) => Some(name.at),
                None => values.get(names.len()).map(|value| value.at),
            };
            if let Some(at) = odd {
                return Err(self.error_at(at, "one value per column"));
            }
            Action::Insert(names.into_iter().zip(values).collect())
        } else if self.eat("UPDATE") {
            table = self.name()?;
            self.need("SET")?;
            let fields = self.list(|p| {
                let name = p.name()?;
                p.need("=")?;
                Ok((name, p.value()?))
            })?;
            Action::Update(self.key()?, fields)
        } else if self.eat("DELETE") {
            self.need("FROM")?;
            table = self.name()?;
            Action::Delete(self.key()?)
        } else if self.eat("SELECT") {
            let cols = if self.eat("*") {
                vec![]
            } else {
                self.list(Self::name)?
            };
            self.need("FROM")?;
            table = self.name()?;
            let mut conditions = vec![];
            if self.eat("WHERE") {
                loop {
                    let name = self.name()?;
                    let op = ["<=", ">=", "<>", "!=", "=", "<", ">"]
                        .into_iter()
                        .find(|op| self.eat(op))
                        .ok_or_else(|| self.error("comparison"))?;
                    conditions.push((name, op.into(), self.value()?));
                    if !self.eat("AND") {
                        break;
                    }
                    if conditions.len() >= 32 {
                        self.skip();
                        return Err(self.error("at most 32 conditions"));
                    }
                }
            }
            let order = if self.eat("ORDER") {
                self.need("BY")?;
                let key = self.name()?;
                let desc = self.eat("DESC");
                if !desc {
                    self.eat("ASC");
                }
                Some((key, desc))
            } else {
                None
            };
            let limit = if self.eat("LIMIT") {
                let At { v, at } = self.value()?;
                match v {
                    Value::Number(n) => Some(
                        n.as_i64()
                            .filter(|n| (0..=1000).contains(n))
                            .ok_or_else(|| self.error_at(at, "LIMIT 0 to 1000"))?
                            as usize,
                    ),
                    _ => return Err(self.error_at(at, "integer limit")),
                }
            } else {
                None
            };
            Action::Select {
                cols,
                conditions,
                order,
                limit,
            }
        } else {
            return Err(self.error("SELECT, INSERT, UPDATE, DELETE or CREATE TABLE"));
        };
        self.eat(";");
        self.skip();
        if self.pos != self.text.len() {
            return Err(self.error("end of statement"));
        }
        if self.params.as_ref().is_some_and(|p| p.len() != 0) {
            // about the parameters, not a place in the text
            return Err("expected fewer parameters".into());
        }
        Ok(Statement { table, action })
    }
}

pub fn parse(text: &str, params: &[Value]) -> Result<Statement> {
    parse_with(text, Some(params.iter()))
}

fn parse_with(text: &str, params: Option<std::slice::Iter<Value>>) -> Result<Statement> {
    if text.len() > 65536 {
        return Err("SQL exceeds 64 KiB".into());
    }
    Parser {
        text,
        pos: 0,
        params,
    }
    .statement()
}

/// The statement with `?` for every value, so the same query with different
/// values has one shape (#108). `None` if it doesn't parse: then nothing in
/// it can be told apart from a value, and no part of it may be shown.
///
/// It is written out from the parsed statement, never by editing the text.
/// Only names, and words from this function, can appear in it.
#[cfg_attr(not(test), expect(dead_code))] // until the server records requests
pub(crate) fn shape(text: &str) -> Option<String> {
    fn names(list: &[At<String>]) -> String {
        let list: Vec<&str> = list.iter().map(|name| name.v.as_str()).collect();
        list.join(", ")
    }
    let Statement { table, action } = parse_with(text, None).ok()?;
    let table = table.v;
    Some(match action {
        Action::Create(fields, conditional) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(name, kind)| format!("{} {kind}", name.v))
                .collect();
            let conditional = if conditional { "IF NOT EXISTS " } else { "" };
            format!("CREATE TABLE {conditional}{table} ({})", fields.join(", "))
        }
        Action::Insert(fields) => {
            let values = vec!["?"; fields.len()].join(", ");
            let columns: Vec<At<String>> = fields.into_iter().map(|(name, _)| name).collect();
            format!(
                "INSERT INTO {table} ({}) VALUES ({values})",
                names(&columns)
            )
        }
        Action::Update(_, fields) => {
            let fields: Vec<String> = fields.iter().map(|(k, _)| format!("{} = ?", k.v)).collect();
            format!("UPDATE {table} SET {} WHERE id = ?", fields.join(", "))
        }
        Action::Delete(_) => format!("DELETE FROM {table} WHERE id = ?"),
        Action::Select {
            cols,
            conditions,
            order,
            limit,
        } => {
            let cols = if cols.is_empty() {
                "*".into()
            } else {
                names(&cols)
            };
            let mut out = format!("SELECT {cols} FROM {table}");
            for (i, (name, op, _)) in conditions.iter().enumerate() {
                let word = if i == 0 { "WHERE" } else { "AND" };
                out += &format!(" {word} {} {op} ?", name.v);
            }
            if let Some((name, descending)) = order {
                out += &format!(" ORDER BY {}", name.v);
                if descending {
                    out += " DESC";
                }
            }
            if limit.is_some() {
                out += " LIMIT ?";
            }
            out
        }
    })
}

/// Refuses a repeated column, pointing at the repeat.
fn unique<'a>(text: &str, names: impl Iterator<Item = &'a At<String>>) -> Result<()> {
    let mut seen: Vec<&str> = vec![];
    for At { v: k, at } in names {
        if seen.contains(&k.as_str()) {
            return Err(error_at(text, *at, format_args!("duplicate column {k}")));
        }
        seen.push(k);
    }
    Ok(())
}

fn id(text: &str, At { v, at }: &At<Value>) -> Result<String> {
    let key = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) if n.as_i64().is_some() => n.as_i64().unwrap().to_string(),
        _ => return Err(error_at(text, *at, "id must be text or integer")),
    };
    check_id(&key).map_err(|e| error_at(text, *at, e))?;
    Ok(key)
}

fn validate(text: &str, schema: &Value, fields: &Fields) -> Result<()> {
    unique(text, fields.iter().map(|(k, _)| k))?;
    for (k, v) in fields {
        check_type(text, schema, k, v)?;
    }
    Ok(())
}

/// Whether column `k` exists and takes `v`. A collection the document API
/// made has no schema (null), and takes anything.
fn check_type(text: &str, schema: &Value, k: &At<String>, v: &At<Value>) -> Result<()> {
    if *schema == Value::Null {
        return Ok(());
    }
    let At { v: k, at } = k;
    let Some(Value::String(t)) = schema.get(k) else {
        return Err(error_at(text, *at, format_args!("unknown column {k}")));
    };
    let ok = match (t.as_str(), &v.v) {
        (_, Value::Null) | ("JSON", _) => true,
        ("TEXT", Value::String(_)) => true,
        ("INT" | "INTEGER", Value::Number(n)) => n.as_i64().is_some(),
        ("REAL", Value::Number(_)) => true,
        ("BOOLEAN", Value::Bool(_)) => true,
        _ => false,
    };
    if !ok {
        return Err(error_at(
            text,
            v.at,
            format_args!("column {k} requires {t}"),
        ));
    }
    Ok(())
}

/// The `id` in `WHERE id = value`; the value's position stands in for it.
fn id_column(at: usize) -> At<String> {
    At { v: "id".into(), at }
}

fn cmp(a: &Value, b: &Value) -> Ordering {
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Null => 0,
            Value::Bool(_) => 1,
            Value::Number(_) => 2,
            Value::String(_) => 3,
            _ => 4,
        }
    }
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.cmp(b),
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        _ => rank(a).cmp(&rank(b)),
    }
}
fn matches(a: &Value, op: &str, b: &Value) -> bool {
    if matches!(a, Value::Null) || matches!(b, Value::Null) {
        return false;
    }
    if op == "=" {
        return a == b;
    }
    if op == "!=" || op == "<>" {
        return a != b;
    }
    if std::mem::discriminant(a) != std::mem::discriminant(b)
        || matches!(a, Value::Array(_) | Value::Object(_))
    {
        return false;
    }
    let c = cmp(a, b);
    match op {
        "<" => c.is_lt(),
        ">" => c.is_gt(),
        "<=" => !c.is_gt(),
        _ => !c.is_lt(),
    }
}

fn rows(affected: usize, scanned: usize, items: Vec<Value>) -> Result<String> {
    let out = format!(
        r#"{{"affected":{affected},"scanned":{scanned},"rows":{}}}"#,
        Value::Array(items).to_json()
    );
    if out.len() > MAX_DOC_LEN {
        return Err("SQL result exceeds 4 MiB; reduce LIMIT".into());
    }
    Ok(out)
}

/// Why [`Engine::sql_as`] didn't run a statement.
#[derive(Debug, PartialEq, Eq)]
pub enum SqlError {
    /// The statement parsed, it writes, and the caller is read-only (#129).
    /// Nothing ran.
    ReadOnly,
    /// Anything else: syntax, parameters, or an error while it ran.
    Other(String),
}

impl Engine {
    /// Execute one statement. A mutation addresses one primary key.
    pub fn sql(&self, text: &str, params: &[Value]) -> Result<String> {
        self.sql_as(text, params, false).map_err(|e| match e {
            SqlError::ReadOnly => "read-only".into(),
            SqlError::Other(e) => e,
        })
    }

    /// [`Engine::sql`] for a caller that may be read-only: with `read_only`,
    /// only a parsed SELECT runs; every other statement is
    /// [`SqlError::ReadOnly`]. The check is on the parsed statement, not
    /// its text, so it holds whatever the text looks like.
    pub fn sql_as(
        &self,
        text: &str,
        params: &[Value],
        read_only: bool,
    ) -> std::result::Result<String, SqlError> {
        self.sql_until(text, params, read_only, &|| false)
    }

    /// [`Engine::sql_as`] for a caller that may stop wanting the answer.
    /// A SELECT asks `cancelled` before each page it scans and fails once it
    /// says true. Statements that write never ask.
    pub(crate) fn sql_until(
        &self,
        text: &str,
        params: &[Value],
        read_only: bool,
        cancelled: &dyn Fn() -> bool,
    ) -> std::result::Result<String, SqlError> {
        let stmt = parse(text, params).map_err(SqlError::Other)?;
        if read_only && !matches!(stmt.action, Action::Select { .. }) {
            return Err(SqlError::ReadOnly);
        }
        self.run_sql(text, stmt, cancelled).map_err(SqlError::Other)
    }

    /// `text` is what `stmt` was parsed from, for the positions in errors.
    fn run_sql(&self, text: &str, stmt: Statement, cancelled: &dyn Fn() -> bool) -> Result<String> {
        let Statement {
            table: At { v: table, at },
            action,
        } = stmt;
        let table_error = |msg: &str| error_at(text, at, msg);
        let key = format!("\0sql\0{table}");
        if let Action::Create(fields, conditional) = action {
            unique(text, fields.iter().map(|(k, _)| k))?;
            if !fields
                .iter()
                .any(|(k, t)| k.v == "id" && matches!(t.as_str(), "TEXT" | "INTEGER" | "INT"))
            {
                return Err(table_error("declare an id TEXT or INTEGER column"));
            }
            let _g = lock(&self.doc_locks().registry);
            let ck = coll_key(&table);
            if self.get_system(&ck).map_err(err)?.is_some() {
                if conditional {
                    return rows(0, 0, vec![]);
                }
                return Err(table_error(&format!("{table} already exists")));
            }
            let schema = Value::Object(
                fields
                    .into_iter()
                    .map(|(k, t)| (k.v, Value::String(t)))
                    .collect(),
            );
            let mut batch = WriteBatch::new();
            batch.put(&key, &schema.to_json());
            batch.put(&ck, "{}");
            self.write_system(batch).map_err(err)?;
            return rows(0, 0, vec![]);
        }
        let schema = match self.get_system(&key).map_err(err)? {
            Some(s) => json::parse(&s, Default::default()).map_err(err)?,
            None if self.get_system(&coll_key(&table)).map_err(err)?.is_some() => Value::Null,
            None => return Err(table_error(&format!("unknown table {table}"))),
        };
        match action {
            Action::Create(..) => unreachable!(),
            Action::Insert(mut fields) => {
                validate(text, &schema, &fields)?;
                let i = fields
                    .iter()
                    .position(|(k, _)| k.v == "id")
                    .ok_or_else(|| table_error("INSERT requires id"))?;
                let key = id(text, &fields.remove(i).1)?;
                let fields = fields.into_iter().map(|(k, v)| (k.v, v.v)).collect();
                self.doc_insert(&table, &key, &Value::Object(fields))
                    .map_err(err)?;
                rows(1, 0, vec![])
            }
            Action::Delete(v) => {
                check_type(text, &schema, &id_column(v.at), &v)?;
                let deleted = self.doc_delete(&table, &id(text, &v)?).map_err(err)?;
                rows(deleted as usize, deleted as usize, vec![])
            }
            Action::Update(v, fields) => {
                validate(text, &schema, &fields)?;
                check_type(text, &schema, &id_column(v.at), &v)?;
                if let Some((k, _)) = fields.iter().find(|(k, _)| k.v == "id") {
                    return Err(error_at(text, k.at, "cannot change the primary key"));
                }
                let key = id(text, &v)?;
                let _guard = self.doc_locks().stripe(&table, &key);
                let Some(old) = self.doc_read(&table, &key).map_err(err)? else {
                    return rows(0, 0, vec![]);
                };
                let Value::Object(mut data) = old.clone() else {
                    return Err("expected object".into());
                };
                for (k, v) in fields {
                    data.retain(|(name, _)| *name != k.v);
                    data.push((k.v, v.v));
                }
                let new = Value::Object(data);
                let json = stored(&new).map_err(err)?;
                self.doc_write(&table, &key, Some(&old), Some((&new, json)))
                    .map_err(err)?;
                rows(1, 1, vec![])
            }
            Action::Select {
                cols,
                conditions,
                order,
                limit,
            } => {
                if schema != Value::Null {
                    for k in cols
                        .iter()
                        .chain(conditions.iter().map(|c| &c.0))
                        .chain(order.iter().map(|o| &o.0))
                    {
                        if schema.get(&k.v).is_none() {
                            let msg = format!("unknown column {}", k.v);
                            return Err(error_at(text, k.at, msg));
                        }
                    }
                }
                unique(text, cols.iter())?;
                let limit = limit.unwrap_or(1000);
                let numeric = matches!(schema.get("id"),Some(Value::String(t)) if t!="TEXT");
                let mut after = None;
                let mut scanned = 0;
                let mut result: Vec<(Value, usize)> = vec![];
                let mut bytes = 0;
                if limit == 0 {
                    return rows(0, 0, vec![]);
                }
                loop {
                    if cancelled() {
                        return Err("query cancelled".into());
                    }
                    let page = self
                        .doc_scan_text(&table, after.as_deref(), 256, 1 << 20)
                        .map_err(err)?;
                    if page.is_empty() {
                        break;
                    }
                    for (key, s) in page {
                        scanned += 1;
                        if scanned > 1_000_000 {
                            return Err("SQL scan exceeds one million rows".into());
                        }
                        after = Some(key.clone());
                        let mut row = load(&s).map_err(err)?;
                        let Value::Object(ref mut fields) = row else {
                            return Err("expected object".into());
                        };
                        fields.retain(|(k, _)| k != "id");
                        let pk = if numeric {
                            // a document written through the document API
                            // with a non-numeric id isn't a row of this
                            // table: skip it rather than fail every SELECT
                            let Some(n) = Number::parse(&key) else {
                                continue;
                            };
                            Value::Number(n)
                        } else {
                            Value::String(key)
                        };
                        fields.insert(0, ("id".into(), pk));
                        if conditions.iter().any(|(k, op, v)| {
                            !matches(row.get(&k.v).unwrap_or(&Value::Null), op, &v.v)
                        }) {
                            continue;
                        }
                        // Keep only the requested best rows. Ties keep primary-key order.
                        let index = if let Some((At { v: key, .. }, descending)) = &order {
                            let value = row.get(key).unwrap_or(&Value::Null);
                            result.partition_point(|(other, _)| {
                                let c = cmp(other.get(key).unwrap_or(&Value::Null), value);
                                if *descending {
                                    !c.is_lt()
                                } else {
                                    !c.is_gt()
                                }
                            })
                        } else {
                            result.len()
                        };
                        if index >= limit {
                            continue;
                        }
                        if result.len() == limit {
                            if let Some((_, size)) = result.pop() {
                                bytes -= size;
                            }
                        }
                        let size = s.len() + 512;
                        bytes += size;
                        if bytes > 32 * 1024 * 1024 {
                            return Err("SQL sorting budget exceeded".into());
                        }
                        result.insert(index, (row, size));
                        if order.is_none() && result.len() == limit {
                            break;
                        }
                    }
                    if order.is_none() && result.len() == limit {
                        break;
                    }
                }
                let mut result: Vec<Value> = result.into_iter().map(|(v, _)| v).collect();
                if !cols.is_empty() {
                    for row in &mut result {
                        *row = Value::Object(
                            cols.iter()
                                .map(|k| {
                                    (k.v.clone(), row.get(&k.v).cloned().unwrap_or(Value::Null))
                                })
                                .collect(),
                        );
                    }
                }
                rows(0, scanned, result)
            }
        }
    }
}

#[cfg(test)]
mod tests;
