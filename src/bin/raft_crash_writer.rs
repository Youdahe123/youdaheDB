//! Test helper for #23: writes Raft state and log entries as fast as it
//! can, printing each one only after it is durable, until it is killed.
//! `tests/raft_crash.rs` kills it with SIGKILL and checks that everything
//! it printed survived.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
use std::io::{self, Write};
use std::path::Path;
use youdaheDB::env::std_env;
use youdaheDB::raft::{Entry, HardState, RaftStorage};

/// Must match the test's copy, so a wrong entry is caught, not just a missing one.
fn data_for(index: u64) -> Vec<u8> {
    let seed = format!("entry-{index}-");
    seed.repeat(200 / seed.len() + 1).into_bytes()[..200].to_vec()
}

fn main() -> io::Result<()> {
    let Some(dir) = std::env::args().nth(1) else {
        eprintln!("usage: raft_crash_writer <dir>");
        std::process::exit(2);
    };
    let mut s = RaftStorage::open(&std_env(), Path::new(&dir), 1)?;
    let mut out = io::stdout().lock();
    for step in 0u64.. {
        let hs = s.hard_state();
        if step % 4 == 0 || hs.term == 0 {
            let term = hs.term + 1;
            let vote = term % 5;
            s.set_hard_state(HardState {
                term,
                voted_for: Some(vote),
            })?;
            writeln!(out, "H {term} {vote}")?;
        } else {
            let first = s.last_index() + 1;
            let n = 1 + first % 3;
            let entries: Vec<Entry> = (first..first + n)
                .map(|index| Entry {
                    term: hs.term,
                    index,
                    data: data_for(index),
                })
                .collect();
            s.append(&entries)?;
            writeln!(out, "A {} {}", s.last_index(), hs.term)?;
        }
        out.flush()?;
    }
    Ok(())
}
