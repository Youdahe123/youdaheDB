//! The wire protocol, versions 1 and 2 (#19, #127). `docs/protocol.md` is the full
//! description; this module encodes and decodes it for the server and for
//! clients.
//!
//! Every message, in both directions, is one frame:
//!
//! ```text
//! [len: u32][kind: u8][flags: u8][id: u32][body: len - 6 bytes]
//! ```
//!
//! All integers are little-endian. `len` counts every byte after itself.
//! `flags` is reserved and must be 0. A response carries the id of the
//! request it answers. Strings are `[len: u32][UTF-8 bytes]`; an optional
//! string is a `u8` (0 absent, 1 present) followed by the string if present.

use std::io::{self, Read};

/// First bytes of a Hello body, so a stray client fails at once.
pub const MAGIC: [u8; 4] = *b"YDB\0";
/// The newest protocol version this side speaks.
pub const VERSION: u16 = 3;
/// The oldest version this side still speaks. Version 2 adds the document
/// requests (#127) and version 3 the graph requests (#147); a session at an
/// older version refuses them.
pub const MIN_VERSION: u16 = 1;
/// Bytes of a frame after `len` and before the body: kind, flags, id.
pub const HEADER_LEN: usize = 6;
/// Largest frame accepted before the handshake completes.
pub const MAX_HELLO_FRAME: u32 = 4096;
/// Largest frame accepted after it: a largest value, a largest key and
/// their headers, with room to spare.
pub const MAX_FRAME: u32 = (crate::record::MAX_VALUE_LEN + crate::record::MAX_KEY_LEN + 256) as u32;
/// Largest frame a server sends: a SCAN page holding one largest row (key
/// and value) plus its `next` cursor (another largest key), with headers.
/// Clients read responses with this cap.
pub const MAX_RESPONSE_FRAME: u32 =
    (crate::record::MAX_VALUE_LEN + 2 * crate::record::MAX_KEY_LEN + 1024) as u32;
/// Most rows one SCAN response carries.
pub const MAX_SCAN_ROWS: u32 = 1000;
/// A SCAN page's rows, counted as key + value + [`ROW_OVERHEAD`] each, stay
/// within this many bytes, except that a page always holds at least one
/// row: a single largest row still fits in [`MAX_RESPONSE_FRAME`].
pub const MAX_SCAN_BYTES: usize = 4 << 20;
/// Bytes a row adds to a ROWS body beyond its key and value: two lengths.
pub const ROW_OVERHEAD: usize = 8;
/// Largest key and value, the engine's own limits.
pub const MAX_KEY_LEN: usize = crate::record::MAX_KEY_LEN;
pub const MAX_VALUE_LEN: usize = crate::record::MAX_VALUE_LEN;

/// Frame kinds. Requests have the high bit clear, responses have it set.
pub mod kind {
    pub const HELLO: u8 = 0x01;
    pub const PING: u8 = 0x02;
    pub const GET: u8 = 0x03;
    pub const PUT: u8 = 0x04;
    pub const DELETE: u8 = 0x05;
    pub const SCAN: u8 = 0x06;
    /// One SCRAM-SHA-256 message from the client, during the handshake (#117).
    pub const AUTH: u8 = 0x07;
    /// Version 2: JSON documents (#127).
    pub const DOC_INSERT: u8 = 0x10;
    pub const DOC_GET: u8 = 0x11;
    pub const DOC_REPLACE: u8 = 0x12;
    pub const DOC_UPSERT: u8 = 0x13;
    pub const DOC_PATCH: u8 = 0x14;
    pub const DOC_DELETE: u8 = 0x15;
    pub const DOC_SCAN: u8 = 0x16;
    pub const COLLECTIONS: u8 = 0x17;
    /// Version 2: indexes and find-by-field (#128).
    pub const CREATE_INDEX: u8 = 0x18;
    pub const DROP_INDEX: u8 = 0x19;
    pub const INDEXES: u8 = 0x1A;
    pub const FIND: u8 = 0x1B;
    /// Version 3: graphs (#147).
    pub const GRAPH_ADD_NODE: u8 = 0x20;
    pub const GRAPH_NODE: u8 = 0x21;
    pub const GRAPH_REMOVE_NODE: u8 = 0x22;
    pub const GRAPH_ADD_EDGE: u8 = 0x23;
    pub const GRAPH_EDGE: u8 = 0x24;
    pub const GRAPH_REMOVE_EDGE: u8 = 0x25;
    pub const GRAPH_NEIGHBOURS: u8 = 0x26;
    pub const GRAPHS: u8 = 0x27;
    pub const GRAPH_NODES: u8 = 0x28;
    /// Reserved for upgrading the connection to TLS, not yet accepted.
    pub const STARTTLS: u8 = 0x7F;

    pub const WELCOME: u8 = 0x81;
    pub const PONG: u8 = 0x82;
    pub const VALUE: u8 = 0x83;
    pub const OK: u8 = 0x84;
    pub const ROWS: u8 = 0x86;
    /// One SCRAM-SHA-256 message from the server, during the handshake.
    pub const AUTH_REPLY: u8 = 0x87;
    pub const ERROR: u8 = 0xFF;
}

/// Error codes. A client must treat a code it doesn't know as a generic
/// failure, so new codes can be added without a new version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErrorCode(pub u16);

impl ErrorCode {
    /// The frame itself was unreadable (bad length). The server closes.
    pub const BAD_FRAME: ErrorCode = ErrorCode(1);
    /// A well-framed request the server can't decode or doesn't know.
    pub const BAD_REQUEST: ErrorCode = ErrorCode(2);
    /// A key, value or frame over the limits.
    pub const TOO_LARGE: ErrorCode = ErrorCode(3);
    /// No version in common. The server closes.
    pub const UNSUPPORTED_VERSION: ErrorCode = ErrorCode(4);
    /// A request before a successful Hello. The server closes.
    pub const HANDSHAKE_REQUIRED: ErrorCode = ErrorCode(5);
    /// Authentication failed or the mechanism is not offered. The server closes.
    pub const AUTH_FAILED: ErrorCode = ErrorCode(6);
    /// The engine returned an error; the message has its text.
    pub const ENGINE: ErrorCode = ErrorCode(7);
    /// Out of connections or memory. On connect the server closes;
    /// for a request, retry later.
    pub const BUSY: ErrorCode = ErrorCode(8);
    /// The server is stopping. It closes.
    pub const SHUTTING_DOWN: ErrorCode = ErrorCode(9);
    /// Version 2: an insert of a document id that already exists.
    pub const CONFLICT: ErrorCode = ErrorCode(10);
    /// Version 2: a replace, patch or delete of a document that doesn't exist.
    pub const NOT_FOUND: ErrorCode = ErrorCode(11);
    /// Version 2: a bad collection name, id, document or patch; the
    /// message says which, with the byte offset for JSON.
    pub const INVALID_DOCUMENT: ErrorCode = ErrorCode(12);
    /// Version 2: a find on an index that is still being built (#128).
    pub const INDEX_BUILDING: ErrorCode = ErrorCode(13);
    /// A request that writes, from a read-only user (#129). Nothing ran;
    /// the connection stays open.
    pub const READ_ONLY: ErrorCode = ErrorCode(14);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Opens every connection. `mechanism` names how the client will
    /// authenticate; `"NONE"` without a users file, `"SCRAM-SHA-256"` with one.
    Hello {
        min_version: u16,
        max_version: u16,
        capabilities: u32,
        mechanism: String,
    },
    Ping,
    Get {
        key: String,
    },
    Put {
        key: String,
        value: String,
    },
    Delete {
        key: String,
    },
    /// Live keys in `[start, end)`, at most `limit` rows (capped at
    /// [`MAX_SCAN_ROWS`]; 0 is a bad request).
    Scan {
        start: Option<String>,
        end: Option<String>,
        limit: u32,
    },
    /// A SCRAM message (client-first or client-final), only between Hello
    /// and Welcome.
    Auth {
        data: String,
    },
    /// Version 2. Answered with Ok, or CONFLICT if the id exists.
    DocInsert {
        coll: String,
        id: String,
        doc: String,
    },
    /// Version 2. Answered with Value: the document's JSON, or none.
    DocGet {
        coll: String,
        id: String,
    },
    /// Version 2. Answered with Ok, or NOT_FOUND.
    DocReplace {
        coll: String,
        id: String,
        doc: String,
    },
    /// Version 2. Answered with Ok.
    DocUpsert {
        coll: String,
        id: String,
        doc: String,
    },
    /// Version 2. An RFC 7396 merge patch (an object). Answered with Value:
    /// the patched document. NOT_FOUND if it doesn't exist.
    DocPatch {
        coll: String,
        id: String,
        patch: String,
    },
    /// Version 2. Answered with Ok, or NOT_FOUND.
    DocDelete {
        coll: String,
        id: String,
    },
    /// Version 2. Documents in id order after `after`, at most `limit` (capped
    /// like Scan). Answered with Rows of (id, JSON); `next` is the last id
    /// when there may be more, to send as the next `after`.
    DocScan {
        coll: String,
        after: Option<String>,
        limit: u32,
    },
    /// Version 2. Collection names after `after`, at most `limit` (capped
    /// like Scan). Answered with Rows of (name, ""); `next` is the last name
    /// when there may be more, to send as the next `after`.
    Collections {
        after: Option<String>,
        limit: u32,
    },
    /// Version 2. Answered with Ok once the index exists (it fills in the
    /// background); CONFLICT if it already does.
    CreateIndex {
        coll: String,
        path: String,
    },
    /// Version 2. Answered with Ok, or NOT_FOUND.
    DropIndex {
        coll: String,
        path: String,
    },
    /// Version 2. Answered with Rows of (path, `{"state":..}` JSON), no `next`.
    Indexes {
        coll: String,
    },
    /// Version 2. Documents whose value at `path` meets `cond`, via a ready
    /// index. Answered with Rows of (id, JSON); `next` to send as `after`.
    /// INDEX_BUILDING while the index fills, NOT_FOUND with no index.
    Find {
        coll: String,
        path: String,
        cond: FindCond,
        after: Option<String>,
        limit: u32,
    },
    /// Version 3. Adds a node or replaces its properties (a JSON object).
    /// Answered with Ok.
    GraphAddNode {
        graph: String,
        id: String,
        props: String,
    },
    /// Version 3. Answered with Value: the node's properties, or none.
    GraphNode {
        graph: String,
        id: String,
    },
    /// Version 3. Removes a node and every edge naming it, atomically.
    /// Answered with Ok, NOT_FOUND, or TOO_LARGE past one batch.
    GraphRemoveNode {
        graph: String,
        id: String,
    },
    /// Version 3. Adds an edge or replaces its properties. Answered with Ok,
    /// or NOT_FOUND naming a missing node.
    GraphAddEdge {
        graph: String,
        src: String,
        label: String,
        dst: String,
        props: String,
    },
    /// Version 3. Answered with Value: the edge's properties, or none.
    GraphEdge {
        graph: String,
        src: String,
        label: String,
        dst: String,
    },
    /// Version 3. Answered with Ok, or NOT_FOUND.
    GraphRemoveEdge {
        graph: String,
        src: String,
        label: String,
        dst: String,
    },
    /// Version 3. A node's edges in (label, id) order, `out` or in, only
    /// labelled `label` if given, after the cursor `after` (a row's key).
    /// Answered with Rows of (`<label>\0<id>`, properties JSON for out, ""
    /// for in); `next` is the last row's key when there may be more.
    GraphNeighbours {
        graph: String,
        id: String,
        out: bool,
        label: Option<String>,
        after: Option<String>,
        limit: u32,
    },
    /// Version 3. Graph names after `after`. Answered like Collections.
    Graphs {
        after: Option<String>,
        limit: u32,
    },
    /// Version 3. A graph's nodes in id order after `after`. Answered with
    /// Rows of (id, properties JSON), `next` as DocScan.
    GraphNodes {
        graph: String,
        after: Option<String>,
        limit: u32,
    },
}

/// A FIND condition; values are JSON text of scalars.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FindCond {
    Eq(String),
    /// Bounds as (JSON, inclusive).
    Range {
        lower: Option<(String, bool)>,
        upper: Option<(String, bool)>,
    },
}

impl Request {
    /// The protocol version that introduced this request.
    pub fn since(&self) -> u16 {
        match self {
            Request::DocInsert { .. }
            | Request::DocGet { .. }
            | Request::DocReplace { .. }
            | Request::DocUpsert { .. }
            | Request::DocPatch { .. }
            | Request::DocDelete { .. }
            | Request::DocScan { .. }
            | Request::Collections { .. }
            | Request::CreateIndex { .. }
            | Request::DropIndex { .. }
            | Request::Indexes { .. }
            | Request::Find { .. } => 2,
            Request::GraphAddNode { .. }
            | Request::GraphNode { .. }
            | Request::GraphRemoveNode { .. }
            | Request::GraphAddEdge { .. }
            | Request::GraphEdge { .. }
            | Request::GraphRemoveEdge { .. }
            | Request::GraphNeighbours { .. }
            | Request::Graphs { .. }
            | Request::GraphNodes { .. } => 3,
            _ => 1,
        }
    }

    /// Whether this request changes data. A read-only user's writes are
    /// refused before they run (#129). Every request is listed, so a new
    /// one must be classified here before it compiles.
    pub fn is_write(&self) -> bool {
        match self {
            Request::Put { .. }
            | Request::Delete { .. }
            | Request::DocInsert { .. }
            | Request::DocReplace { .. }
            | Request::DocUpsert { .. }
            | Request::DocPatch { .. }
            | Request::DocDelete { .. }
            | Request::CreateIndex { .. }
            | Request::DropIndex { .. }
            | Request::GraphAddNode { .. }
            | Request::GraphRemoveNode { .. }
            | Request::GraphAddEdge { .. }
            | Request::GraphRemoveEdge { .. } => true,
            Request::Hello { .. }
            | Request::Auth { .. }
            | Request::Ping
            | Request::Get { .. }
            | Request::Scan { .. }
            | Request::DocGet { .. }
            | Request::DocScan { .. }
            | Request::Collections { .. }
            | Request::Indexes { .. }
            | Request::Find { .. }
            | Request::GraphNode { .. }
            | Request::GraphEdge { .. }
            | Request::GraphNeighbours { .. }
            | Request::Graphs { .. }
            | Request::GraphNodes { .. } => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    Welcome {
        version: u16,
        capabilities: u32,
    },
    Pong,
    /// None: the key has no live value.
    Value(Option<String>),
    Ok,
    /// A page of rows. `next` is present when there may be more: send the
    /// same SCAN again with `start = next` for the following page. Pages
    /// are not a snapshot; writes between them show up or don't.
    Rows {
        rows: Vec<(String, String)>,
        next: Option<String>,
    },
    /// A SCRAM message (server-first or server-final), answering an Auth.
    AuthReply {
        data: String,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

/// Why a frame body could not be decoded, as the error the server sends back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WireError {
    pub code: ErrorCode,
    pub message: String,
}

impl WireError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        WireError {
            code,
            message: message.into(),
        }
    }

    fn bad(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::BAD_REQUEST, message)
    }
}

impl From<WireError> for io::Error {
    fn from(e: WireError) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, e.message)
    }
}

/// A frame read off the wire, body not yet decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub kind: u8,
    pub flags: u8,
    pub id: u32,
    pub body: Vec<u8>,
}

/// Checks a frame's `len` against `max`. Below the header is a bad frame,
/// over `max` too large; either way the stream can't be trusted after it.
pub fn check_len(len: u32, max: u32) -> Result<(), WireError> {
    if (len as usize) < HEADER_LEN {
        return Err(WireError::new(
            ErrorCode::BAD_FRAME,
            format!("frame length {len} is shorter than its header"),
        ));
    }
    if len > max {
        return Err(WireError::new(
            ErrorCode::TOO_LARGE,
            format!("frame length {len} is over the limit of {max}"),
        ));
    }
    Ok(())
}

/// Reads one frame with no deadline, refusing one longer than `max`. For
/// clients; the server reads with deadlines of its own.
pub fn read_frame(r: &mut impl Read, max: u32) -> io::Result<Frame> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len);
    check_len(len, max)?;
    let mut rest = vec![0u8; len as usize];
    r.read_exact(&mut rest)?;
    let body = rest.split_off(HEADER_LEN);
    Ok(Frame {
        kind: rest[0],
        flags: rest[1],
        id: u32::from_le_bytes(rest[2..6].try_into().unwrap()),
        body,
    })
}

struct Writer(Vec<u8>);

impl Writer {
    fn frame(kind: u8, id: u32) -> Self {
        let mut b = Vec::with_capacity(64);
        b.extend([0u8; 4]); // len, filled in by finish
        b.push(kind);
        b.push(0); // flags
        b.extend(id.to_le_bytes());
        Writer(b)
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend(v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend(v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend(s.as_bytes());
    }
    fn opt(&mut self, s: Option<&str>) {
        match s {
            None => self.u8(0),
            Some(s) => {
                self.u8(1);
                self.str(s);
            }
        }
    }
    fn finish(mut self) -> Vec<u8> {
        let len = (self.0.len() - 4) as u32;
        self.0[..4].copy_from_slice(&len.to_le_bytes());
        self.0
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize, what: &str) -> Result<&'a [u8], WireError> {
        if self.0.len() < n {
            return Err(WireError::bad(format!("body ends inside {what}")));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self, what: &str) -> Result<u8, WireError> {
        Ok(self.take(1, what)?[0])
    }
    fn u16(&mut self, what: &str) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(self.take(2, what)?.try_into().unwrap()))
    }
    fn u32(&mut self, what: &str) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(self.take(4, what)?.try_into().unwrap()))
    }
    // the length is checked against what is left before anything is
    // allocated, so a lying length costs nothing
    fn str(&mut self, what: &str) -> Result<String, WireError> {
        let len = self.u32(what)? as usize;
        let bytes = self.take(len, what)?;
        String::from_utf8(bytes.to_vec())
            .map_err(|_| WireError::bad(format!("{what} is not valid UTF-8")))
    }
    fn opt(&mut self, what: &str) -> Result<Option<String>, WireError> {
        match self.u8(what)? {
            0 => Ok(None),
            1 => self.str(what).map(Some),
            b => Err(WireError::bad(format!(
                "{what}: presence byte {b}, not 0 or 1"
            ))),
        }
    }
    fn key(&mut self) -> Result<String, WireError> {
        let key = self.str("key")?;
        if key.len() > MAX_KEY_LEN {
            return Err(WireError::new(
                ErrorCode::TOO_LARGE,
                format!(
                    "key of {} bytes is over the limit of {MAX_KEY_LEN}",
                    key.len()
                ),
            ));
        }
        Ok(key)
    }
    // a collection name or document id: bounded before anything else
    fn name(&mut self, what: &str) -> Result<String, WireError> {
        let s = self.str(what)?;
        if s.len() > crate::docs::MAX_ID_LEN {
            return Err(WireError::new(
                ErrorCode::TOO_LARGE,
                format!("{what} of {} bytes is over the limit", s.len()),
            ));
        }
        Ok(s)
    }
    // an index path: bounded before anything else
    fn path(&mut self) -> Result<String, WireError> {
        let s = self.str("path")?;
        if s.len() > 1024 {
            return Err(WireError::new(ErrorCode::TOO_LARGE, "index path too long"));
        }
        Ok(s)
    }
    fn json(&mut self, what: &str) -> Result<String, WireError> {
        let s = self.str(what)?;
        if s.len() > MAX_VALUE_LEN {
            return Err(WireError::new(
                ErrorCode::TOO_LARGE,
                format!(
                    "{what} of {} bytes is over the limit of {MAX_VALUE_LEN}",
                    s.len()
                ),
            ));
        }
        Ok(s)
    }
    fn end(self) -> Result<(), WireError> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(WireError::bad(format!(
                "{} bytes after the last field",
                self.0.len()
            )))
        }
    }
}

impl Request {
    /// The complete frame for this request.
    pub fn encode(&self, id: u32) -> Vec<u8> {
        let mut w;
        match self {
            Request::Hello {
                min_version,
                max_version,
                capabilities,
                mechanism,
            } => {
                w = Writer::frame(kind::HELLO, id);
                w.0.extend(MAGIC);
                w.u16(*min_version);
                w.u16(*max_version);
                w.u32(*capabilities);
                w.str(mechanism);
            }
            Request::Ping => w = Writer::frame(kind::PING, id),
            Request::Get { key } => {
                w = Writer::frame(kind::GET, id);
                w.str(key);
            }
            Request::Put { key, value } => {
                w = Writer::frame(kind::PUT, id);
                w.str(key);
                w.str(value);
            }
            Request::Delete { key } => {
                w = Writer::frame(kind::DELETE, id);
                w.str(key);
            }
            Request::Scan { start, end, limit } => {
                w = Writer::frame(kind::SCAN, id);
                w.opt(start.as_deref());
                w.opt(end.as_deref());
                w.u32(*limit);
            }
            Request::Auth { data } => {
                w = Writer::frame(kind::AUTH, id);
                w.str(data);
            }
            Request::DocInsert {
                coll,
                id: doc_id,
                doc,
            }
            | Request::DocReplace {
                coll,
                id: doc_id,
                doc,
            }
            | Request::DocUpsert {
                coll,
                id: doc_id,
                doc,
            }
            | Request::DocPatch {
                coll,
                id: doc_id,
                patch: doc,
            } => {
                let k = match self {
                    Request::DocInsert { .. } => kind::DOC_INSERT,
                    Request::DocReplace { .. } => kind::DOC_REPLACE,
                    Request::DocUpsert { .. } => kind::DOC_UPSERT,
                    _ => kind::DOC_PATCH,
                };
                w = Writer::frame(k, id);
                w.str(coll);
                w.str(doc_id);
                w.str(doc);
            }
            Request::DocGet { coll, id: doc_id } | Request::DocDelete { coll, id: doc_id } => {
                let k = if matches!(self, Request::DocGet { .. }) {
                    kind::DOC_GET
                } else {
                    kind::DOC_DELETE
                };
                w = Writer::frame(k, id);
                w.str(coll);
                w.str(doc_id);
            }
            Request::DocScan { coll, after, limit } => {
                w = Writer::frame(kind::DOC_SCAN, id);
                w.str(coll);
                w.opt(after.as_deref());
                w.u32(*limit);
            }
            Request::Collections { after, limit } => {
                w = Writer::frame(kind::COLLECTIONS, id);
                w.opt(after.as_deref());
                w.u32(*limit);
            }
            Request::CreateIndex { coll, path } | Request::DropIndex { coll, path } => {
                let k = if matches!(self, Request::CreateIndex { .. }) {
                    kind::CREATE_INDEX
                } else {
                    kind::DROP_INDEX
                };
                w = Writer::frame(k, id);
                w.str(coll);
                w.str(path);
            }
            Request::GraphAddNode {
                graph,
                id: n,
                props,
            } => {
                w = Writer::frame(kind::GRAPH_ADD_NODE, id);
                w.str(graph);
                w.str(n);
                w.str(props);
            }
            Request::GraphNode { graph, id: n } | Request::GraphRemoveNode { graph, id: n } => {
                let k = if matches!(self, Request::GraphNode { .. }) {
                    kind::GRAPH_NODE
                } else {
                    kind::GRAPH_REMOVE_NODE
                };
                w = Writer::frame(k, id);
                w.str(graph);
                w.str(n);
            }
            Request::GraphAddEdge {
                graph,
                src,
                label,
                dst,
                props,
            } => {
                w = Writer::frame(kind::GRAPH_ADD_EDGE, id);
                for s in [graph, src, label, dst, props] {
                    w.str(s);
                }
            }
            Request::GraphEdge {
                graph,
                src,
                label,
                dst,
            }
            | Request::GraphRemoveEdge {
                graph,
                src,
                label,
                dst,
            } => {
                let k = if matches!(self, Request::GraphEdge { .. }) {
                    kind::GRAPH_EDGE
                } else {
                    kind::GRAPH_REMOVE_EDGE
                };
                w = Writer::frame(k, id);
                for s in [graph, src, label, dst] {
                    w.str(s);
                }
            }
            Request::GraphNeighbours {
                graph,
                id: n,
                out,
                label,
                after,
                limit,
            } => {
                w = Writer::frame(kind::GRAPH_NEIGHBOURS, id);
                w.str(graph);
                w.str(n);
                w.u8(if *out { 0 } else { 1 });
                w.opt(label.as_deref());
                w.opt(after.as_deref());
                w.u32(*limit);
            }
            Request::Graphs { after, limit } => {
                w = Writer::frame(kind::GRAPHS, id);
                w.opt(after.as_deref());
                w.u32(*limit);
            }
            Request::GraphNodes {
                graph,
                after,
                limit,
            } => {
                w = Writer::frame(kind::GRAPH_NODES, id);
                w.str(graph);
                w.opt(after.as_deref());
                w.u32(*limit);
            }
            Request::Indexes { coll } => {
                w = Writer::frame(kind::INDEXES, id);
                w.str(coll);
            }
            Request::Find {
                coll,
                path,
                cond,
                after,
                limit,
            } => {
                w = Writer::frame(kind::FIND, id);
                w.str(coll);
                w.str(path);
                match cond {
                    FindCond::Eq(v) => {
                        w.u8(0);
                        w.str(v);
                    }
                    FindCond::Range { lower, upper } => {
                        w.u8(1);
                        for b in [lower, upper] {
                            w.opt(b.as_ref().map(|(v, _)| v.as_str()));
                            w.u8(b.as_ref().is_some_and(|(_, inc)| *inc) as u8);
                        }
                    }
                }
                w.opt(after.as_deref());
                w.u32(*limit);
            }
        }
        w.finish()
    }

    /// Decodes a request body. Every malformed body is an error, never a
    /// panic: short fields, lengths past the end, bad UTF-8, trailing bytes.
    pub fn decode(kind: u8, body: &[u8]) -> Result<Request, WireError> {
        let mut r = Reader(body);
        let req = match kind {
            kind::HELLO => {
                if r.take(4, "magic")? != MAGIC {
                    return Err(WireError::bad("not a youdaheDB client (bad magic)"));
                }
                Request::Hello {
                    min_version: r.u16("min_version")?,
                    max_version: r.u16("max_version")?,
                    capabilities: r.u32("capabilities")?,
                    mechanism: r.str("mechanism")?,
                }
            }
            kind::PING => Request::Ping,
            kind::GET => Request::Get { key: r.key()? },
            kind::PUT => {
                let key = r.key()?;
                let value = r.str("value")?;
                if value.len() > MAX_VALUE_LEN {
                    return Err(WireError::new(
                        ErrorCode::TOO_LARGE,
                        format!(
                            "value of {} bytes is over the limit of {MAX_VALUE_LEN}",
                            value.len()
                        ),
                    ));
                }
                Request::Put { key, value }
            }
            kind::DELETE => Request::Delete { key: r.key()? },
            kind::SCAN => {
                let start = r.opt("start")?;
                let end = r.opt("end")?;
                let limit = r.u32("limit")?;
                if limit == 0 {
                    return Err(WireError::bad("scan limit 0"));
                }
                Request::Scan { start, end, limit }
            }
            kind::AUTH => Request::Auth {
                data: r.str("data")?,
            },
            kind::DOC_INSERT | kind::DOC_REPLACE | kind::DOC_UPSERT | kind::DOC_PATCH => {
                let coll = r.name("collection")?;
                let id = r.name("id")?;
                let doc = r.json("document")?;
                match kind {
                    kind::DOC_INSERT => Request::DocInsert { coll, id, doc },
                    kind::DOC_REPLACE => Request::DocReplace { coll, id, doc },
                    kind::DOC_UPSERT => Request::DocUpsert { coll, id, doc },
                    _ => Request::DocPatch {
                        coll,
                        id,
                        patch: doc,
                    },
                }
            }
            kind::DOC_GET | kind::DOC_DELETE => {
                let coll = r.name("collection")?;
                let id = r.name("id")?;
                if kind == kind::DOC_GET {
                    Request::DocGet { coll, id }
                } else {
                    Request::DocDelete { coll, id }
                }
            }
            kind::DOC_SCAN => {
                let coll = r.name("collection")?;
                let after = r.opt("after")?;
                if after
                    .as_ref()
                    .is_some_and(|a| a.len() > crate::docs::MAX_ID_LEN)
                {
                    return Err(WireError::new(
                        ErrorCode::TOO_LARGE,
                        "after is over the id limit",
                    ));
                }
                let limit = r.u32("limit")?;
                if limit == 0 {
                    return Err(WireError::bad("scan limit 0"));
                }
                Request::DocScan { coll, after, limit }
            }
            kind::CREATE_INDEX | kind::DROP_INDEX => {
                let coll = r.name("collection")?;
                let path = r.path()?;
                if kind == kind::CREATE_INDEX {
                    Request::CreateIndex { coll, path }
                } else {
                    Request::DropIndex { coll, path }
                }
            }
            kind::INDEXES => Request::Indexes {
                coll: r.name("collection")?,
            },
            kind::FIND => {
                let coll = r.name("collection")?;
                let path = r.path()?;
                let cond = match r.u8("op")? {
                    0 => FindCond::Eq(r.json("value")?),
                    1 => {
                        let mut bound = |what: &str| -> Result<Option<(String, bool)>, WireError> {
                            let v = r.opt(what)?;
                            if v.as_ref().is_some_and(|v| v.len() > MAX_VALUE_LEN) {
                                return Err(WireError::new(
                                    ErrorCode::TOO_LARGE,
                                    format!("{what} is over the value limit"),
                                ));
                            }
                            let inc = match r.u8("inclusive")? {
                                0 => false,
                                1 => true,
                                b => {
                                    return Err(WireError::bad(format!(
                                        "inclusive byte {b}, not 0 or 1"
                                    )))
                                }
                            };
                            Ok(v.map(|v| (v, inc)))
                        };
                        let lower = bound("lower")?;
                        let upper = bound("upper")?;
                        FindCond::Range { lower, upper }
                    }
                    op => return Err(WireError::bad(format!("find op {op}, not 0 or 1"))),
                };
                let after = r.opt("after")?;
                if after
                    .as_ref()
                    .is_some_and(|a| a.len() > crate::docs::index::MAX_CURSOR_LEN)
                {
                    return Err(WireError::new(ErrorCode::TOO_LARGE, "find cursor too long"));
                }
                let limit = r.u32("limit")?;
                if limit == 0 {
                    return Err(WireError::bad("find limit 0"));
                }
                Request::Find {
                    coll,
                    path,
                    cond,
                    after,
                    limit,
                }
            }
            kind::COLLECTIONS => {
                let after = r.opt("after")?;
                if after
                    .as_ref()
                    .is_some_and(|a| a.len() > crate::docs::MAX_COLLECTION_LEN)
                {
                    return Err(WireError::new(
                        ErrorCode::TOO_LARGE,
                        "after is over the collection name limit",
                    ));
                }
                let limit = r.u32("limit")?;
                if limit == 0 {
                    return Err(WireError::bad("collections limit 0"));
                }
                Request::Collections { after, limit }
            }
            kind::GRAPH_ADD_NODE => Request::GraphAddNode {
                graph: r.name("graph")?,
                id: r.name("id")?,
                props: r.json("props")?,
            },
            kind::GRAPH_NODE | kind::GRAPH_REMOVE_NODE => {
                let graph = r.name("graph")?;
                let id = r.name("id")?;
                if kind == kind::GRAPH_NODE {
                    Request::GraphNode { graph, id }
                } else {
                    Request::GraphRemoveNode { graph, id }
                }
            }
            kind::GRAPH_ADD_EDGE => Request::GraphAddEdge {
                graph: r.name("graph")?,
                src: r.name("src")?,
                label: r.name("label")?,
                dst: r.name("dst")?,
                props: r.json("props")?,
            },
            kind::GRAPH_EDGE | kind::GRAPH_REMOVE_EDGE => {
                let graph = r.name("graph")?;
                let src = r.name("src")?;
                let label = r.name("label")?;
                let dst = r.name("dst")?;
                if kind == kind::GRAPH_EDGE {
                    Request::GraphEdge {
                        graph,
                        src,
                        label,
                        dst,
                    }
                } else {
                    Request::GraphRemoveEdge {
                        graph,
                        src,
                        label,
                        dst,
                    }
                }
            }
            kind::GRAPH_NEIGHBOURS => {
                let graph = r.name("graph")?;
                let id = r.name("id")?;
                let out = match r.u8("dir")? {
                    0 => true,
                    1 => false,
                    b => return Err(WireError::bad(format!("dir byte {b}, not 0 or 1"))),
                };
                let label = r.opt("label")?;
                let after = r.opt("after")?;
                // a label, NUL and an id
                let longest = crate::graph::MAX_NAME_LEN + 1 + crate::graph::MAX_ID_LEN;
                if label
                    .as_ref()
                    .is_some_and(|l| l.len() > crate::graph::MAX_NAME_LEN)
                    || after.as_ref().is_some_and(|a| a.len() > longest)
                {
                    return Err(WireError::new(
                        ErrorCode::TOO_LARGE,
                        "label or cursor over the limit",
                    ));
                }
                let limit = r.u32("limit")?;
                if limit == 0 {
                    return Err(WireError::bad("neighbours limit 0"));
                }
                Request::GraphNeighbours {
                    graph,
                    id,
                    out,
                    label,
                    after,
                    limit,
                }
            }
            kind::GRAPHS => {
                let after = r.opt("after")?;
                if after
                    .as_ref()
                    .is_some_and(|a| a.len() > crate::graph::MAX_NAME_LEN)
                {
                    return Err(WireError::new(
                        ErrorCode::TOO_LARGE,
                        "after is over the graph name limit",
                    ));
                }
                let limit = r.u32("limit")?;
                if limit == 0 {
                    return Err(WireError::bad("graphs limit 0"));
                }
                Request::Graphs { after, limit }
            }
            kind::GRAPH_NODES => {
                let graph = r.name("graph")?;
                let after = r.opt("after")?;
                if after
                    .as_ref()
                    .is_some_and(|a| a.len() > crate::graph::MAX_ID_LEN)
                {
                    return Err(WireError::new(
                        ErrorCode::TOO_LARGE,
                        "after is over the id limit",
                    ));
                }
                let limit = r.u32("limit")?;
                if limit == 0 {
                    return Err(WireError::bad("nodes limit 0"));
                }
                Request::GraphNodes {
                    graph,
                    after,
                    limit,
                }
            }
            other => return Err(WireError::bad(format!("unknown request kind {other:#04x}"))),
        };
        r.end()?;
        Ok(req)
    }
}

impl Response {
    /// The complete frame for this response, answering request `id`.
    pub fn encode(&self, id: u32) -> Vec<u8> {
        let mut w;
        match self {
            Response::Welcome {
                version,
                capabilities,
            } => {
                w = Writer::frame(kind::WELCOME, id);
                w.u16(*version);
                w.u32(*capabilities);
            }
            Response::Pong => w = Writer::frame(kind::PONG, id),
            Response::Value(v) => {
                w = Writer::frame(kind::VALUE, id);
                w.opt(v.as_deref());
            }
            Response::Ok => w = Writer::frame(kind::OK, id),
            Response::Rows { rows, next } => {
                w = Writer::frame(kind::ROWS, id);
                w.u32(rows.len() as u32);
                for (k, v) in rows {
                    w.str(k);
                    w.str(v);
                }
                w.opt(next.as_deref());
            }
            Response::AuthReply { data } => {
                w = Writer::frame(kind::AUTH_REPLY, id);
                w.str(data);
            }
            Response::Error { code, message } => {
                w = Writer::frame(kind::ERROR, id);
                w.u16(code.0);
                w.str(message);
            }
        }
        w.finish()
    }

    /// Decodes a response body; malformed input is an error, never a panic.
    pub fn decode(kind: u8, body: &[u8]) -> Result<Response, WireError> {
        let mut r = Reader(body);
        let resp = match kind {
            kind::WELCOME => Response::Welcome {
                version: r.u16("version")?,
                capabilities: r.u32("capabilities")?,
            },
            kind::PONG => Response::Pong,
            kind::VALUE => Response::Value(r.opt("value")?),
            kind::OK => Response::Ok,
            kind::ROWS => {
                let count = r.u32("row count")?;
                // each row is at least 8 bytes, so a lying count can't
                // reserve more than the body could hold
                let mut rows = Vec::with_capacity((count as usize).min(r.0.len() / 8));
                for _ in 0..count {
                    let k = r.str("row key")?;
                    let v = r.str("row value")?;
                    rows.push((k, v));
                }
                Response::Rows {
                    rows,
                    next: r.opt("next")?,
                }
            }
            kind::AUTH_REPLY => Response::AuthReply {
                data: r.str("data")?,
            },
            kind::ERROR => Response::Error {
                code: ErrorCode(r.u16("code")?),
                message: r.str("message")?,
            },
            other => {
                return Err(WireError::bad(format!(
                    "unknown response kind {other:#04x}"
                )))
            }
        };
        r.end()?;
        Ok(resp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(frame: &[u8]) -> Frame {
        read_frame(&mut &frame[..], MAX_FRAME).unwrap()
    }

    #[test]
    fn every_request_and_response_round_trips() {
        let requests = [
            Request::Hello {
                min_version: 1,
                max_version: 3,
                capabilities: 0xDEAD_BEEF,
                mechanism: "NONE".into(),
            },
            Request::Ping,
            Request::Get { key: "".into() },
            Request::Put {
                key: "k é 日本".into(),
                value: "v".repeat(1000),
            },
            Request::Delete { key: "k".into() },
            Request::Scan {
                start: None,
                end: Some("z".into()),
                limit: 7,
            },
            Request::Scan {
                start: Some("".into()),
                end: None,
                limit: 1,
            },
            Request::GraphAddNode {
                graph: "g".into(),
                id: "ada é".into(),
                props: r#"{"a":1}"#.into(),
            },
            Request::GraphNode {
                graph: "g".into(),
                id: "a".into(),
            },
            Request::GraphRemoveNode {
                graph: "g".into(),
                id: "a".into(),
            },
            Request::GraphAddEdge {
                graph: "g".into(),
                src: "a".into(),
                label: "L".into(),
                dst: "b".into(),
                props: "{}".into(),
            },
            Request::GraphEdge {
                graph: "g".into(),
                src: "a".into(),
                label: "L".into(),
                dst: "b".into(),
            },
            Request::GraphRemoveEdge {
                graph: "g".into(),
                src: "a".into(),
                label: "L".into(),
                dst: "b".into(),
            },
            Request::GraphNeighbours {
                graph: "g".into(),
                id: "a".into(),
                out: false,
                label: Some("L".into()),
                after: Some("L\0b".into()),
                limit: 3,
            },
            Request::GraphNeighbours {
                graph: "g".into(),
                id: "a".into(),
                out: true,
                label: None,
                after: None,
                limit: 1,
            },
            Request::Graphs {
                after: Some("g".into()),
                limit: 2,
            },
            Request::GraphNodes {
                graph: "g".into(),
                after: None,
                limit: 5,
            },
        ];
        for (i, req) in requests.iter().enumerate() {
            if matches!(req, Request::GraphNode { .. }) {
                assert_eq!(req.since(), 3);
            }
            let f = split(&req.encode(i as u32 + 40));
            assert_eq!((f.flags, f.id), (0, i as u32 + 40));
            assert_eq!(&Request::decode(f.kind, &f.body).unwrap(), req);
        }
        let responses = [
            Response::Welcome {
                version: 1,
                capabilities: 5,
            },
            Response::Pong,
            Response::Value(None),
            Response::Value(Some("".into())),
            Response::Ok,
            Response::Rows {
                rows: vec![],
                next: None,
            },
            Response::Rows {
                rows: vec![("a".into(), "1".into()), ("b".into(), "".into())],
                next: Some("b\0".into()),
            },
            Response::Error {
                code: ErrorCode(999),
                message: "from the future".into(),
            },
        ];
        for resp in responses {
            let f = split(&resp.encode(u32::MAX));
            assert_eq!(f.id, u32::MAX);
            assert_eq!(Response::decode(f.kind, &f.body).unwrap(), resp);
        }
    }

    #[test]
    fn malformed_bodies_are_errors_not_panics() {
        let put = Request::Put {
            key: "key".into(),
            value: "value".into(),
        }
        .encode(1);
        let body = &put[4 + HEADER_LEN..];
        // every truncation, and one byte too many
        for cut in 0..body.len() {
            let e = Request::decode(kind::PUT, &body[..cut]).unwrap_err();
            assert_eq!(e.code, ErrorCode::BAD_REQUEST, "cut at {cut}");
        }
        let mut long = body.to_vec();
        long.push(0);
        assert!(Request::decode(kind::PUT, &long).is_err());

        // a string length far past the end of the body
        let mut lying = vec![0xFF, 0xFF, 0xFF, 0x7F];
        lying.extend(b"abc");
        assert!(Request::decode(kind::GET, &lying).is_err());
        // invalid UTF-8
        let bad = [2, 0, 0, 0, 0xC3, 0x28];
        assert!(Request::decode(kind::GET, &bad)
            .unwrap_err()
            .message
            .contains("UTF-8"));
        // a presence byte that is neither 0 nor 1
        assert!(Request::decode(kind::SCAN, &[2, 0, 1, 0, 0, 0]).is_err());
        // limit 0, unknown kinds, the reserved ones, a response kind
        assert!(Request::decode(kind::SCAN, &[0, 0, 0, 0, 0, 0]).is_err());
        for k in [0x00, 0x42, kind::STARTTLS, kind::PONG] {
            assert_eq!(
                Request::decode(k, &[]).unwrap_err().code,
                ErrorCode::BAD_REQUEST
            );
        }
        // bad magic
        let mut hello = Request::Hello {
            min_version: 1,
            max_version: 1,
            capabilities: 0,
            mechanism: "NONE".into(),
        }
        .encode(0);
        hello[4 + HEADER_LEN] = b'X';
        assert!(Request::decode(kind::HELLO, &hello[4 + HEADER_LEN..]).is_err());
        // a ROWS count that lies about how many rows follow
        assert!(Response::decode(kind::ROWS, &[0xFF, 0xFF, 0xFF, 0xFF, 0]).is_err());
    }

    #[test]
    fn graph_bodies_cut_or_mangled_are_errors_not_panics() {
        let reqs = [
            Request::GraphAddEdge {
                graph: "g".into(),
                src: "a".into(),
                label: "L".into(),
                dst: "b".into(),
                props: r#"{"x":1}"#.into(),
            },
            Request::GraphNeighbours {
                graph: "g".into(),
                id: "a".into(),
                out: true,
                label: Some("L".into()),
                after: Some("L\0b".into()),
                limit: 9,
            },
            Request::GraphNodes {
                graph: "g".into(),
                after: Some("a".into()),
                limit: 9,
            },
            Request::Graphs {
                after: None,
                limit: 9,
            },
            Request::GraphRemoveEdge {
                graph: "g".into(),
                src: "a".into(),
                label: "L".into(),
                dst: "b".into(),
            },
        ];
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        for req in &reqs {
            let frame = req.encode(1);
            let k = frame[4];
            let body = &frame[4 + HEADER_LEN..];
            // every truncation is a bad request
            for cut in 0..body.len() {
                assert_eq!(
                    Request::decode(k, &body[..cut]).unwrap_err().code,
                    ErrorCode::BAD_REQUEST,
                    "{req:?} cut at {cut}"
                );
            }
            // random byte flips decode or fail, but never panic
            for _ in 0..2000 {
                let mut b = body.to_vec();
                for _ in 0..3 {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let i = (seed % b.len() as u64) as usize;
                    b[i] = (seed >> 32) as u8;
                }
                let _ = Request::decode(k, &b);
            }
        }
        // a direction byte that is neither 0 nor 1
        let mut nb = reqs[1].encode(1)[4 + HEADER_LEN..].to_vec();
        nb[4 + 1 + 4 + 1] = 2;
        assert!(Request::decode(kind::GRAPH_NEIGHBOURS, &nb).is_err());
    }

    #[test]
    fn oversized_keys_and_values_are_too_large() {
        let key = "k".repeat(MAX_KEY_LEN + 1);
        let f = split(&Request::Get { key }.encode(0));
        assert_eq!(
            Request::decode(f.kind, &f.body).unwrap_err().code,
            ErrorCode::TOO_LARGE
        );
        let value = "v".repeat(MAX_VALUE_LEN + 1);
        let frame = Request::Put {
            key: "k".into(),
            value,
        }
        .encode(0);
        let f = read_frame(&mut &frame[..], u32::MAX).unwrap();
        assert_eq!(
            Request::decode(f.kind, &f.body).unwrap_err().code,
            ErrorCode::TOO_LARGE
        );
        // the largest legal put fits in a request frame, and the largest
        // page (one largest row plus a largest cursor) in a response frame
        let page = Response::Rows {
            rows: vec![("k".repeat(MAX_KEY_LEN), "v".repeat(MAX_VALUE_LEN))],
            next: Some("n".repeat(MAX_KEY_LEN + 1)),
        }
        .encode(0);
        assert!(page.len() - 4 <= MAX_RESPONSE_FRAME as usize);
        let frame = Request::Put {
            key: "k".repeat(MAX_KEY_LEN),
            value: "v".repeat(MAX_VALUE_LEN),
        }
        .encode(0);
        assert!(frame.len() - 4 <= MAX_FRAME as usize);
    }

    #[test]
    fn frame_lengths_are_checked_before_anything_is_read() {
        assert_eq!(
            check_len(5, MAX_FRAME).unwrap_err().code,
            ErrorCode::BAD_FRAME
        );
        assert_eq!(
            check_len(0, MAX_FRAME).unwrap_err().code,
            ErrorCode::BAD_FRAME
        );
        assert_eq!(
            check_len(MAX_HELLO_FRAME + 1, MAX_HELLO_FRAME)
                .unwrap_err()
                .code,
            ErrorCode::TOO_LARGE
        );
        assert!(check_len(6, MAX_HELLO_FRAME).is_ok());
        // a 4 GiB length with no bytes behind it fails without allocating
        let e = read_frame(&mut &[0xFF, 0xFF, 0xFF, 0xFF][..], MAX_FRAME).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
    }
}
