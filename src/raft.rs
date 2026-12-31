//! Raft consensus (M4, #54). Built bottom-up: durable state first (#23),
//! then election (#24), replication (#25) and commit (#26).

pub mod node;
pub mod storage;

pub use node::{AppendResult, Body, Config, Message, Node, Output, ProposeError, Role};
pub use storage::{Entry, HardState, Index, NodeId, RaftStorage, Term};
