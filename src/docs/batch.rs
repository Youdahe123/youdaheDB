//! Batch writes (#212): keys and documents, all or nothing, one fsync.
//!
//! Every operation is blind (it doesn't depend on what is stored), so a
//! batch can be sent again after a lost answer.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::{
    check_collection, check_id, coll_key, doc_key, load, lock, parse_document, stored, DocError,
};
use crate::engine::{check_user_key, Engine, WriteBatch};
use crate::record::{check_size, MAX_BATCH_BODY};

/// Most operations in one batch.
pub const MAX_BATCH_OPS: usize = 10_000;

// Index entries can make a batch far bigger than its request: a document of
// 10 KB can have 1 MB of them. Once all the batches being built hold this
// much, the rest are built one at a time, so many at once can't fill the
// memory.
const LARGE: usize = 6 * 1024 * 1024;

/// One batch's share of [`Locks::building`](super::Locks), given back when
/// the batch is done.
struct Building<'a> {
    all: &'a AtomicUsize,
    mine: usize,
}

impl Building<'_> {
    /// Adds to the share and returns the total for every batch.
    fn add(&mut self, bytes: usize) -> usize {
        self.mine += bytes;
        self.all.fetch_add(bytes, Ordering::Relaxed) + bytes
    }

    fn sub(&mut self, bytes: usize) -> usize {
        self.mine -= bytes;
        self.all.fetch_sub(bytes, Ordering::Relaxed) - bytes
    }
}

impl Drop for Building<'_> {
    fn drop(&mut self) {
        self.all.fetch_sub(self.mine, Ordering::Relaxed);
    }
}

// The most a stored document's index entries can take, from its text alone,
// so a batch that has to wait holds no parsed document. Every value follows
// one of these characters, each entry holds the collection, the id, 64 bytes
// at most of its own, and a value no longer than its text. The limit on
// entries doesn't count here: it is checked after they are made.
fn guess(coll: &str, id: &str, text: Option<&str>) -> usize {
    text.map_or(0, |t| {
        let values = t.bytes().filter(|b| b",[{".contains(b)).count();
        values * (coll.len() + id.len() + 64) + t.len()
    })
}

/// One operation of a batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    Put {
        key: String,
        value: String,
    },
    /// Deleting a missing key is fine.
    Delete {
        key: String,
    },
    /// Writes a document (JSON text) whether or not it exists.
    Upsert {
        coll: String,
        id: String,
        doc: String,
    },
    /// Deleting a missing document is fine.
    DeleteDoc {
        coll: String,
        id: String,
    },
}

/// Why a batch was refused, and which operation was at fault, if one was.
#[derive(Debug)]
pub struct BatchError {
    /// Counting from 0.
    pub op: Option<usize>,
    /// The document that operation is about, as `collection/id`.
    pub doc: Option<String>,
    pub error: DocError,
}

impl BatchError {
    fn at(i: usize, op: &Op, error: DocError) -> BatchError {
        BatchError {
            op: Some(i),
            doc: match op {
                Op::Put { .. } | Op::Delete { .. } => None,
                Op::Upsert { coll, id, .. } | Op::DeleteDoc { coll, id } => {
                    Some(format!("{coll}/{id}").escape_debug().to_string())
                }
            },
            error,
        }
    }

    fn whole(error: DocError) -> BatchError {
        BatchError {
            op: None,
            doc: None,
            error,
        }
    }
}

impl fmt::Display for BatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.op, &self.doc) {
            (Some(i), Some(d)) => write!(f, "batch op {i} ({d}): {}", self.error),
            (Some(i), None) => write!(f, "batch op {i}: {}", self.error),
            (None, _) => write!(f, "{}", self.error),
        }
    }
}

impl std::error::Error for BatchError {}

// what a batch leaves a document as: the operation that says so, and the
// normalized text, or None for a delete
struct Last {
    op: usize,
    text: Option<String>,
}

impl Engine {
    /// Applies `ops` in order as one atomic, durable write with one fsync.
    /// The last operation on a key or document wins. On an error nothing
    /// was written, except [`DocError::Io`] from the engine itself, whose
    /// outcome is unknown until reopen, as for [`Engine::write`].
    ///
    /// Refused: an invalid operation, more than [`MAX_BATCH_OPS`], more than
    /// 16 MiB in the log (documents' index entries included), or a document
    /// a ready index can't take. An index still being built that can't take
    /// one is marked failed instead, as for a single write.
    pub fn write_ops(&self, ops: &[Op]) -> Result<(), BatchError> {
        if ops.len() > MAX_BATCH_OPS {
            return Err(BatchError::whole(DocError::BatchTooLarge(format!(
                "{} operations; the limit is {MAX_BATCH_OPS}",
                ops.len()
            ))));
        }
        let locks = self.doc_locks();
        // before the batch, so it is freed before they are given back
        let mut large = None;
        let mut building = Building {
            all: &locks.building,
            mine: 0,
        };
        // Everything that needs no lock first. One parsed document at a
        // time: a parsed one can take many times its text.
        let mut batch = WriteBatch::new();
        let mut docs: BTreeMap<(&str, &str), Last> = BTreeMap::new();
        let mut upserted: BTreeSet<&str> = BTreeSet::new();
        let mut text_bytes = 0usize;
        for (i, op) in ops.iter().enumerate() {
            let at = |e: DocError| BatchError::at(i, op, e);
            match op {
                Op::Put { key, value } => {
                    check_user_key(key).map_err(|e| at(e.into()))?;
                    check_size(key, Some(value)).map_err(|e| at(e.into()))?;
                    batch.put(key, value);
                }
                Op::Delete { key } => {
                    check_user_key(key).map_err(|e| at(e.into()))?;
                    check_size(key, None).map_err(|e| at(e.into()))?;
                    batch.delete(key);
                }
                Op::Upsert { coll, id, .. } | Op::DeleteDoc { coll, id } => {
                    check_collection(coll).map_err(at)?;
                    check_id(id).map_err(at)?;
                    let text = match op {
                        Op::Upsert { doc, .. } => {
                            upserted.insert(coll);
                            Some(parse_document(doc).and_then(|d| stored(&d)).map_err(at)?)
                        }
                        _ => None,
                    };
                    text_bytes += text.as_ref().map_or(0, String::len);
                    let old = docs.insert((coll, id), Last { op: i, text });
                    text_bytes -= old.and_then(|l| l.text).map_or(0, |t| t.len());
                }
            }
            if batch.body() + text_bytes > MAX_BATCH_BODY {
                return Err(at(too_large()));
            }
        }

        // ascending, each once, as the index backfill takes them
        let stripes: BTreeSet<usize> = docs
            .keys()
            .map(|(coll, id)| locks.stripe_index(coll, id))
            .collect();
        let _stripes: Vec<_> = stripes.into_iter().map(|i| locks.stripe_at(i)).collect();

        // Collections seen for the first time, checked again under the
        // registry lock (see doc_write). An upsert registers its collection
        // even if the batch deletes the document afterwards.
        let io = |e: std::io::Error| BatchError::whole(e.into());
        let mut new = Vec::new();
        for coll in upserted {
            if self.get_system(&coll_key(coll)).map_err(io)?.is_none() {
                new.push(coll_key(coll));
            }
        }
        let _registry = (!new.is_empty()).then(|| lock(&locks.registry));
        for key in new {
            if self.get_system(&key).map_err(io)?.is_none() {
                batch.put(&key, "{}");
            }
        }

        // The documents, each with its index changes. The size is checked
        // after every one: 1,000 small documents can have 2,000,000 entries.
        let mut failing = Vec::new();
        // in the order they were sent, so the first bad one is reported
        let mut docs: Vec<_> = docs.into_iter().collect();
        docs.sort_by_key(|(_, last)| last.op);
        for ((coll, id), last) in docs {
            let at = |e: DocError| BatchError::at(last.op, &ops[last.op], e);
            if self.has_maintained_indexes(coll) {
                let read = || {
                    self.get_system(&doc_key(coll, id))
                        .map_err(|e| at(e.into()))
                };
                let mut old = read()?;
                let guess = guess(coll, id, old.as_deref()) + guess(coll, id, last.text.as_deref());
                // Its holder has all its stripes already and only waits for
                // the definitions and the engine, so waiting here can't
                // deadlock.
                if building.add(guess) > LARGE && large.is_none() {
                    // No budget counts the stored text, so it isn't held
                    // while waiting. Its stripe keeps it from changing.
                    drop(old);
                    large = Some(lock(&locks.large));
                    old = read()?;
                }
                let old = old.as_deref().map(load).transpose().map_err(at)?;
                let doc = last.text.as_deref().map(load).transpose().map_err(at)?;
                let before = batch.body();
                self.index_changes(
                    coll,
                    id,
                    old.as_ref(),
                    doc.as_ref(),
                    &mut failing,
                    &mut batch,
                )
                .map_err(at)?;
                building.add(batch.body() - before);
                // the guess is often far too high: others needn't wait then
                if building.sub(guess) <= LARGE {
                    large = None;
                }
            }
            match &last.text {
                Some(text) => batch.put(&doc_key(coll, id), text),
                None => batch.delete(&doc_key(coll, id)),
            };
            if batch.body() > MAX_BATCH_BODY {
                return Err(at(too_large()));
            }
        }
        self.commit_doc_batch(failing, batch)
            .map_err(BatchError::whole)
    }
}

fn too_large() -> DocError {
    DocError::BatchTooLarge(format!(
        "over {} MiB in the log, index entries included; split it",
        MAX_BATCH_BODY / (1024 * 1024)
    ))
}

#[cfg(test)]
mod tests;
