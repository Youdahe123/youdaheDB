//! What batches hold while they wait for another one's index entries. In its
//! own file because it counts every allocation of the process.
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

use common::{Rig, DIR};
use youdaheDB::config::Config;
use youdaheDB::docs::{IndexState, Op};
use youdaheDB::Engine;

struct Counting;

const TEXT: usize = 3 << 20;
static LIVE: AtomicUsize = AtomicUsize::new(0);
// allocations a stored document would need
static BIG: AtomicUsize = AtomicUsize::new(0);

// realloc is left to the default, which calls these two
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.fetch_add(l.size(), SeqCst);
        if l.size() >= TEXT {
            BIG.fetch_add(1, SeqCst);
        }
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l);
        LIVE.fetch_sub(l.size(), SeqCst);
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(20), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// A request of a few bytes can replace a document of 4 MiB, and no budget
// counts the old text, so a batch that has to wait must not hold it.
#[test]
fn a_waiting_batch_does_not_hold_the_document_it_replaces() {
    const WAITERS: usize = 8;
    let rig = Rig::new(9);
    // big enough that only "d" is in a table file
    let text = format!("[storage]\ndir = \"{DIR}\"\nmemtable_size = \"128MiB\"\n");
    let cfg = Config::parse(&text, "test").unwrap();
    let e = Engine::open_with_config(&rig.env, &cfg).unwrap();
    let index = |coll: &str| {
        e.create_index(coll, "t").unwrap();
        wait_until("the index is ready", || {
            e.indexes(coll).unwrap()[0].state == IndexState::Ready
        });
    };
    let upsert = |coll: &str, id: String, doc: &str| Op::Upsert {
        coll: coll.into(),
        id,
        doc: doc.into(),
    };
    let delete = |coll: &str, id: String| Op::DeleteDoc {
        coll: coll.into(),
        id,
    };
    index("d");
    e.write_ops(&[upsert("d", "slow".into(), r#"{"t":1}"#)])
        .unwrap();
    e.flush().unwrap();
    index("c");
    // commas, so each is guessed to have far more entries than the allowance
    let old = format!(r#"{{"t":1,"s":"{}"}}"#, ",".repeat(TEXT));
    for i in 0..WAITERS {
        e.write_ops(&[upsert("c", format!("old{i}"), &old)])
            .unwrap();
    }
    // Over 6 MiB of real entries, so this batch keeps its turn. Then it reads
    // "slow" from the table file, and is held there.
    let items: Vec<String> = (0..2_000).map(|i| i.to_string()).collect();
    let wide = format!(r#"{{"t":[{}]}}"#, items.join(","));
    let mut first: Vec<Op> = (0..7)
        .map(|i| upsert("c", format!("{i:0>500}"), &wide))
        .collect();
    first.push(delete("d", "slow".into()));
    let reads = &rig.hooks.sst_read;
    let opened = reads.started.load(SeqCst);
    reads.hold(true);
    std::thread::scope(|s| {
        let holder = s.spawn(|| e.write_ops(&first).unwrap());
        reads.wait_started(opened + 1);
        let (live, big) = (LIVE.load(SeqCst), BIG.load(SeqCst));
        let waiters: Vec<_> = (0..WAITERS)
            .map(|i| {
                let op = delete("c", format!("old{i}"));
                let e = &e;
                s.spawn(move || e.write_ops(&[op]).unwrap())
            })
            .collect();
        let read = || BIG.load(SeqCst) - big;
        let held = || LIVE.load(SeqCst).saturating_sub(live);
        let t = Instant::now();
        while (read() < WAITERS || held() >= TEXT) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let (read, held) = (read(), held());
        let waiting = !holder.is_finished() && waiters.iter().all(|w| !w.is_finished());
        // before the asserts: a failed one would leave the threads waiting
        reads.hold(false);
        assert!(waiting, "a batch didn't wait its turn");
        assert!(read >= WAITERS, "only {read} read what they replace");
        assert!(
            held < TEXT,
            "{WAITERS} waiting batches hold {} KiB",
            held / 1024
        );
    });
    for i in 0..WAITERS {
        assert!(e.doc_get("c", &format!("old{i}")).unwrap().is_none());
    }
}
