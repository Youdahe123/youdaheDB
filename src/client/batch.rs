//! Batch writes (#212): many puts, deletes and document writes in one
//! request, all or nothing, with one fsync on the server.

use super::{check_doc, check_key, check_value, Client, Error, Result};
use crate::docs::{Op, MAX_BATCH_OPS};
use crate::wire::{kind, op_len, Request, HEADER_LEN, MAX_FRAME};

/// Writes to send together with [`Client::write`].
///
/// ```no_run
/// # fn main() -> youdaheDB::client::Result<()> {
/// use youdaheDB::client::{Batch, Client};
/// let mut db = Client::connect("127.0.0.1:7878")?;
/// let mut batch = Batch::new();
/// batch
///     .put("greeting", "hi")
///     .upsert("people", "ada", r#"{"age":36}"#)
///     .delete_doc("people", "grace");
/// db.write(&batch)?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Debug, Default)]
pub struct Batch {
    ops: Vec<Op>,
}

impl Batch {
    pub fn new() -> Batch {
        Batch::default()
    }

    pub fn put(&mut self, key: &str, value: &str) -> &mut Batch {
        self.push(Op::Put {
            key: key.into(),
            value: value.into(),
        })
    }

    /// Deleting a missing key is fine.
    pub fn delete(&mut self, key: &str) -> &mut Batch {
        self.push(Op::Delete { key: key.into() })
    }

    /// Writes a document whether or not it exists.
    pub fn upsert(&mut self, coll: &str, id: &str, json: &str) -> &mut Batch {
        self.push(Op::Upsert {
            coll: coll.into(),
            id: id.into(),
            doc: json.into(),
        })
    }

    /// Deleting a missing document is fine, unlike [`Client::delete_doc`],
    /// which reports it.
    pub fn delete_doc(&mut self, coll: &str, id: &str) -> &mut Batch {
        self.push(Op::DeleteDoc {
            coll: coll.into(),
            id: id.into(),
        })
    }

    fn push(&mut self, op: Op) -> &mut Batch {
        self.ops.push(op);
        self
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    // what the server would refuse, found before anything is sent
    fn check(&self) -> Result<()> {
        if self.ops.len() > MAX_BATCH_OPS {
            return Err(Error::InvalidInput(format!(
                "batch of {} operations; the limit is {MAX_BATCH_OPS}",
                self.ops.len()
            )));
        }
        for (i, op) in self.ops.iter().enumerate() {
            match op {
                Op::Put { key, value } => check_key(key).and_then(|()| check_value(value)),
                Op::Delete { key } => check_key(key),
                Op::Upsert { coll, id, doc } => check_doc(coll, Some(id), Some(doc)),
                Op::DeleteDoc { coll, id } => check_doc(coll, Some(id), None),
            }
            .map_err(|e| match e {
                Error::InvalidInput(m) => Error::InvalidInput(format!("batch op {i}: {m}")),
                e => e,
            })?;
        }
        let frame = HEADER_LEN + 4 + self.ops.iter().map(op_len).sum::<usize>();
        if frame > MAX_FRAME as usize {
            return Err(Error::InvalidInput(format!(
                "batch is {frame} bytes; the limit is {MAX_FRAME}. Split it"
            )));
        }
        Ok(())
    }
}

impl Client {
    /// Applies a batch in order, all or nothing; the server answers once it
    /// is durable. The last write to a key or document wins. At most 10,000
    /// operations and about 4 MiB. An empty batch sends nothing.
    ///
    /// An error naming an operation (`batch op 17`, counting from 0) means
    /// nothing was written. A batch whose answer was lost is sent again,
    /// like a put: that gives the same result, but can overwrite a newer
    /// value another client wrote in between.
    ///
    /// Needs a server at protocol version 4: youdaheDB newer than 0.1.9.
    pub fn write(&mut self, batch: &Batch) -> Result<()> {
        batch.check()?;
        if batch.is_empty() {
            return Ok(());
        }
        self.need_v4()?;
        let req = Request::WriteBatch {
            ops: batch.ops.clone(),
        };
        self.call(&req, kind::OK).map(|_| ())
    }

    fn need_v4(&mut self) -> Result<()> {
        self.with_retry(|c| c.ensure_connected())?;
        if self.version < 4 {
            return Err(Error::Protocol(format!(
                "the server speaks protocol version {}; batches need version 4, so update the server",
                self.version
            )));
        }
        Ok(())
    }
}
