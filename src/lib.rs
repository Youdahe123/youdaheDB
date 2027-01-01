#![allow(non_snake_case)]
// no unsafe in the engine (tests may use FFI to set up faults)
#![cfg_attr(not(test), forbid(unsafe_code))]
//! A persistent key-value engine that can be shared between threads.
//!
//! Open a data directory once, then clone [`Engine`] to share that instance.
//!
//! ```no_run
//! use youdaheDB::Engine;
//!
//! # fn main() -> std::io::Result<()> {
//! let db = Engine::open("data")?;
//! let writer = db.clone();
//! std::thread::spawn(move || writer.put("user:1", "alice"))
//!     .join().expect("writer panicked")?;
//! assert_eq!(db.get("user:1")?, Some("alice".to_string()));
//! # Ok(())
//! # }
//! ```
//!
//! The example on youdahedb.dev's Get Started page, kept here so it compiles:
//!
//! ```no_run
//! use youdaheDB::Engine;
//!
//! fn main() -> std::io::Result<()> {
//!     // opens the dir, loads its SSTables, replays the WAL
//!     let db = Engine::open("./data")?;
//!
//!     db.put("user:1", "youdahe")?;
//!     let v = db.get("user:1")?; // Some("youdahe")
//!     db.delete("user:1")?;
//!
//!     // sorted iteration across memtable + every SSTable
//!     for entry in db.scan_prefix("user:")?.iter()? {
//!         let (k, v) = entry?;
//!         println!("{k} = {v}");
//!     }
//!     Ok(())
//! }
//! ```

pub mod backup;
mod bloom;
pub mod client;
pub mod config;
pub mod crypto;
pub mod docs;
mod engine;
pub mod env;
pub mod graph;
mod hash_ring;
pub mod json;
pub mod log;
mod lsm;
mod manifest;
pub mod mcp;
mod memtable;
mod merge;
pub mod raft;
mod rate;
mod record;
pub mod scram;
pub mod server;
#[allow(dead_code)] // until the server records requests
mod slowlog;
mod sstable;
pub mod trace;
pub mod users;
mod wal;
pub mod wire;

pub use engine::{Engine, Scan, WriteBatch};
pub use hash_ring::{HashRing, RingError};
pub use lsm::Stats;
pub use record::{Corruption, Damage};
