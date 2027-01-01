//! Collections of JSON documents (#127), stored as reserved keys in the
//! engine.
//!
//! - a document: `\0d\0<collection>\0<id>` → its normalized JSON text
//! - a collection: `\0c\0<collection>` → `{}`, written in the same batch as
//!   the collection's first document
//!
//! Collection names are `[A-Za-z0-9_-]`, 1–64 characters; ids are 1–512
//! bytes of UTF-8 without NUL. So NUL separates unambiguously, and the
//! prefix `\0d\0<collection>\0` holds exactly one collection, in id order.
//!
//! Documents are JSON objects. Insert, replace, upsert, patch and delete
//! each read and write under one of [`STRIPES`] locks chosen by the
//! document, so two inserts of one id can't both succeed and concurrent
//! patches don't lose updates. Each is one atomic, durable engine batch.

use std::io;
use std::sync::atomic::AtomicUsize;
use std::sync::{Mutex, MutexGuard};

use crate::engine::{Engine, WriteBatch};

pub mod batch;
pub mod enc;
pub mod index;
pub mod sql;

use crate::json::{self, Limits, Value};
pub use batch::{BatchError, Op, MAX_BATCH_OPS};
pub use index::{Cond, FindPage, IndexDef, IndexState};

/// Lock stripes for single-document read-modify-write.
pub const STRIPES: usize = 64;
/// Longest collection name, in characters.
pub const MAX_COLLECTION_LEN: usize = 64;
/// Longest document id, in bytes.
pub const MAX_ID_LEN: usize = 512;
/// Largest stored document: its normalized JSON, in bytes.
pub const MAX_DOC_LEN: usize = crate::record::MAX_VALUE_LEN;

const DOC: &str = "\0d\0";
const COLL: &str = "\0c\0";

/// What can go wrong with a document operation, apart from I/O.
#[derive(Debug)]
pub enum DocError {
    /// A bad collection name or id, an invalid document, or a patch that
    /// isn't an object.
    Invalid(String),
    /// The normalized document is over [`MAX_DOC_LEN`] bytes (or has more
    /// than the parser's item limit of members and elements).
    TooLarge(usize),
    /// A batch over the limit on its operations or its size in the log.
    BatchTooLarge(String),
    /// Insert of an id that already exists.
    Conflict,
    /// Replace or patch of a document that doesn't exist; or a find or
    /// drop with no such index.
    NotFound,
    /// A find on an index still being built.
    Building(String),
    /// The engine failed.
    Io(io::Error),
}

impl std::fmt::Display for DocError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DocError::Invalid(m) => f.write_str(m),
            DocError::TooLarge(n) if *n > MAX_DOC_LEN => write!(
                f,
                "the document is {n} bytes as stored, over the limit of {MAX_DOC_LEN}"
            ),
            DocError::TooLarge(n) => write!(
                f,
                "the document has {n} members and elements, over the limit of {}",
                Limits::default().max_items
            ),
            DocError::Conflict => f.write_str("a document with that id already exists"),
            DocError::BatchTooLarge(why) => write!(f, "the batch is too large: {why}"),
            DocError::NotFound => f.write_str("no document with that id"),
            DocError::Building(p) => write!(
                f,
                "the index on {p:?} is still being built; try again when it's ready"
            ),
            DocError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DocError {}

impl From<io::Error> for DocError {
    fn from(e: io::Error) -> Self {
        DocError::Io(e)
    }
}

pub type DocResult<T> = Result<T, DocError>;

/// The stripe locks, shared by every clone of an engine.
pub(crate) struct Locks {
    stripes: Vec<Mutex<()>>,
    // first inserts take this too, so a collection is registered once
    registry: Mutex<()>,
    // bytes of index entries in all the batches being built; past
    // `batch::LARGE`, only the batch holding `large` goes on. That is taken
    // after the stripes and the registry, before the definitions.
    building: AtomicUsize,
    large: Mutex<()>,
    indexes: index::Indexes,
}

impl Default for Locks {
    fn default() -> Self {
        Locks {
            stripes: (0..STRIPES).map(|_| Mutex::new(())).collect(),
            registry: Mutex::new(()),
            building: AtomicUsize::new(0),
            large: Mutex::new(()),
            indexes: index::Indexes::default(),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Locks {
    fn stripe(&self, coll: &str, id: &str) -> MutexGuard<'_, ()> {
        self.stripe_at(self.stripe_index(coll, id))
    }

    fn stripe_index(&self, coll: &str, id: &str) -> usize {
        // FNV-1a: fixed, so it needs no randomness
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in coll.bytes().chain([0]).chain(id.bytes()) {
            h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        (h % STRIPES as u64) as usize
    }

    fn stripe_at(&self, i: usize) -> MutexGuard<'_, ()> {
        lock(&self.stripes[i])
    }
}

/// Checks a collection name.
pub fn check_collection(coll: &str) -> DocResult<()> {
    if coll.is_empty()
        || coll.len() > MAX_COLLECTION_LEN
        || !coll
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return Err(DocError::Invalid(format!(
            "collection name {coll:?}: use 1 to {MAX_COLLECTION_LEN} letters, digits, '_' or '-'"
        )));
    }
    Ok(())
}

/// Checks a document id.
pub fn check_id(id: &str) -> DocResult<()> {
    if id.is_empty() || id.len() > MAX_ID_LEN || id.contains('\0') {
        return Err(DocError::Invalid(format!(
            "document id: use 1 to {MAX_ID_LEN} bytes, without NUL"
        )));
    }
    Ok(())
}

/// Parses `text` as a document: a JSON object within the limits.
pub fn parse_document(text: &str) -> DocResult<Value> {
    let v = json::parse(text, Limits::default()).map_err(|e| DocError::Invalid(e.to_string()))?;
    if !matches!(v, Value::Object(_)) {
        return Err(DocError::Invalid(
            "a document must be a JSON object, like {\"name\": \"Ada\"}".into(),
        ));
    }
    Ok(v)
}

fn doc_key(coll: &str, id: &str) -> String {
    format!("{DOC}{coll}\0{id}")
}

fn coll_key(coll: &str) -> String {
    format!("{COLL}{coll}")
}

// the stored text, checked against the limits a read parses it with: a
// merge patch can join two documents that each fit into one that doesn't
fn stored(doc: &Value) -> DocResult<String> {
    if !matches!(doc, Value::Object(_)) {
        return Err(DocError::Invalid("a document must be a JSON object".into()));
    }
    let limits = Limits::default();
    let (depth, items) = doc.shape();
    if depth > limits.max_depth {
        return Err(DocError::Invalid(format!(
            "the document nests {depth} deep, over the limit of {}",
            limits.max_depth
        )));
    }
    if items > limits.max_items {
        return Err(DocError::TooLarge(items));
    }
    let text = doc.to_json();
    if text.len() > MAX_DOC_LEN {
        return Err(DocError::TooLarge(text.len()));
    }
    Ok(text)
}

// a batch the engine refuses (over its size limits) is the document's fault
fn batch_error(e: io::Error) -> DocError {
    if e.kind() == io::ErrorKind::InvalidInput {
        DocError::Invalid(format!(
            "the write is too large with its index entries: {e}"
        ))
    } else {
        DocError::Io(e)
    }
}

fn load(text: &str) -> DocResult<Value> {
    // stored text was written by us; failing to parse it is damage. Looser
    // than the write checks, so tightening a limit never strands a
    // document already stored
    let read = Limits {
        max_depth: Limits::default().max_depth,
        max_bytes: usize::MAX,
        max_items: usize::MAX,
    };
    json::parse(text, read).map_err(|e| {
        DocError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a stored document doesn't parse: {e}"),
        ))
    })
}

impl Engine {
    fn doc_read(&self, coll: &str, id: &str) -> DocResult<Option<Value>> {
        self.get_system(&doc_key(coll, id))?
            .map(|t| load(&t))
            .transpose()
    }

    // Writes (or with `new` None, deletes) a document and its index
    // entries in one batch, registering its collection on a first write.
    // The caller holds the document's stripe and passes what's stored now.
    // The registry check outside its lock is safe only because registry
    // keys are never deleted: a future drop-collection must take the
    // registry lock and recheck.
    fn doc_write(
        &self,
        coll: &str,
        id: &str,
        old: Option<&Value>,
        new: Option<(&Value, String)>,
    ) -> DocResult<()> {
        let mut batch = WriteBatch::new();
        let mut failing = Vec::new();
        self.index_changes(
            coll,
            id,
            old,
            new.as_ref().map(|(v, _)| *v),
            &mut failing,
            &mut batch,
        )?;
        let _registry = match new {
            None => {
                batch.delete(&doc_key(coll, id));
                None
            }
            Some((_, text)) => {
                batch.put(&doc_key(coll, id), &text);
                let ck = coll_key(coll);
                if self.get_system(&ck)?.is_none() {
                    let g = lock(&self.doc_locks().registry);
                    if self.get_system(&ck)?.is_none() {
                        batch.put(&ck, "{}");
                    }
                    Some(g)
                } else {
                    None
                }
            }
        };
        self.commit_doc_batch(failing, batch)
    }

    fn commit_doc_batch(&self, failing: Vec<index::Failing>, batch: WriteBatch) -> DocResult<()> {
        if failing.is_empty() {
            self.write_system(batch).map_err(batch_error)
        } else {
            // the indexes' states are checked and changed under the
            // definitions lock, held through the commit, so the backfill
            // can't mark one ready in between
            self.commit_failing(failing, batch)
        }
    }

    // the stored document, read only when an index needs it
    fn old_for_indexes(&self, coll: &str, id: &str) -> DocResult<Option<Value>> {
        if self.has_maintained_indexes(coll) {
            self.doc_read(coll, id)
        } else {
            Ok(None)
        }
    }

    /// Adds a document. [`DocError::Conflict`] if the id exists.
    pub fn doc_insert(&self, coll: &str, id: &str, doc: &Value) -> DocResult<()> {
        check_collection(coll)?;
        check_id(id)?;
        let text = stored(doc)?;
        let _g = self.doc_locks().stripe(coll, id);
        if self.get_system(&doc_key(coll, id))?.is_some() {
            return Err(DocError::Conflict);
        }
        self.doc_write(coll, id, None, Some((doc, text)))
    }

    /// Reads a document.
    pub fn doc_get(&self, coll: &str, id: &str) -> DocResult<Option<Value>> {
        check_collection(coll)?;
        check_id(id)?;
        self.doc_read(coll, id)
    }

    /// Replaces a document. [`DocError::NotFound`] if it doesn't exist.
    pub fn doc_replace(&self, coll: &str, id: &str, doc: &Value) -> DocResult<()> {
        check_collection(coll)?;
        check_id(id)?;
        let text = stored(doc)?;
        let _g = self.doc_locks().stripe(coll, id);
        if self.get_system(&doc_key(coll, id))?.is_none() {
            return Err(DocError::NotFound);
        }
        let old = self.old_for_indexes(coll, id)?;
        self.doc_write(coll, id, old.as_ref(), Some((doc, text)))
    }

    /// Writes a document whether or not it exists.
    pub fn doc_upsert(&self, coll: &str, id: &str, doc: &Value) -> DocResult<()> {
        check_collection(coll)?;
        check_id(id)?;
        let text = stored(doc)?;
        let _g = self.doc_locks().stripe(coll, id);
        let old = self.old_for_indexes(coll, id)?;
        self.doc_write(coll, id, old.as_ref(), Some((doc, text)))
    }

    /// Applies an RFC 7396 merge patch and returns the result. The patch
    /// must be an object, so a document stays one.
    pub fn doc_patch(&self, coll: &str, id: &str, patch: &Value) -> DocResult<Value> {
        check_collection(coll)?;
        check_id(id)?;
        if !matches!(patch, Value::Object(_)) {
            return Err(DocError::Invalid(
                "a patch must be a JSON object; use replace to swap a whole document".into(),
            ));
        }
        let _g = self.doc_locks().stripe(coll, id);
        let Some(old) = self.doc_read(coll, id)? else {
            return Err(DocError::NotFound);
        };
        let mut doc = old.clone();
        doc.merge_patch(patch);
        let text = stored(&doc)?;
        self.doc_write(coll, id, Some(&old), Some((&doc, text)))?;
        Ok(doc)
    }

    /// Deletes a document; `false` if it didn't exist. The collection stays
    /// registered.
    pub fn doc_delete(&self, coll: &str, id: &str) -> DocResult<bool> {
        check_collection(coll)?;
        check_id(id)?;
        let _g = self.doc_locks().stripe(coll, id);
        let Some(text) = self.get_system(&doc_key(coll, id))? else {
            return Ok(false);
        };
        let old = if self.has_maintained_indexes(coll) {
            Some(load(&text)?)
        } else {
            None
        };
        self.doc_write(coll, id, old.as_ref(), None)?;
        Ok(true)
    }

    /// Up to `limit` documents in id order, after `after` if given.
    pub fn doc_scan(
        &self,
        coll: &str,
        after: Option<&str>,
        limit: usize,
    ) -> DocResult<Vec<(String, Value)>> {
        self.doc_scan_text(coll, after, limit, usize::MAX)?
            .into_iter()
            .map(|(id, t)| Ok((id, load(&t)?)))
            .collect()
    }

    /// Documents as stored (normalized JSON), in id order after `after`:
    /// at most `limit`, and once their ids and text reach `max_bytes`, one
    /// more and no further. At least one if any remain.
    pub(crate) fn doc_scan_text(
        &self,
        coll: &str,
        after: Option<&str>,
        limit: usize,
        max_bytes: usize,
    ) -> DocResult<Vec<(String, String)>> {
        check_collection(coll)?;
        let prefix = format!("{DOC}{coll}\0");
        // the first key strictly after `after` is `after` + NUL
        let start = match after {
            Some(a) => format!("{prefix}{a}\0"),
            None => prefix.clone(),
        };
        let end = format!("{DOC}{coll}\u{1}");
        let scan = self.scan_range_system(Some(&start), Some(&end))?;
        let mut out = Vec::new();
        let mut bytes = 0usize;
        // once the budget is reached, one more row is read: it tells the
        // caller there is more, even when a single document fills the page
        let mut past_budget = false;
        for entry in scan.iter()? {
            if out.len() >= limit {
                break;
            }
            if bytes >= max_bytes {
                if past_budget {
                    break;
                }
                past_budget = true;
            }
            let (k, v) = entry?;
            let id = k[prefix.len()..].to_string();
            bytes = bytes.saturating_add(id.len() + v.len());
            out.push((id, v));
        }
        Ok(out)
    }

    /// Every collection that has had a document, in name order.
    pub fn collections(&self) -> DocResult<Vec<String>> {
        self.collections_after(None, usize::MAX)
    }

    /// Up to `limit` collection names after `after`, in name order.
    pub fn collections_after(&self, after: Option<&str>, limit: usize) -> DocResult<Vec<String>> {
        // names have no NUL, so the first key after `after` is `after` + NUL
        let start = match after {
            Some(a) => format!("{COLL}{a}\0"),
            None => COLL.to_string(),
        };
        let end = "\0c\u{1}";
        let scan = self.scan_range_system(Some(&start), Some(end))?;
        let mut out = Vec::new();
        for entry in scan.iter()? {
            if out.len() >= limit {
                break;
            }
            let (k, _) = entry?;
            out.push(k[COLL.len()..].to_string());
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests;
