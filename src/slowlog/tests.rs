use super::*;
use crate::env::{Env, MemEnv};
use crate::trace::Op;
use crate::Engine;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeSet;

const MIN: Duration = Duration::from_secs(60);
const LIMIT: Duration = Duration::from_millis(100);

fn log(memory: usize) -> (Arc<MemEnv>, SlowLog) {
    let mem = Arc::new(MemEnv::new(108));
    let env: EnvRef = mem.clone();
    (mem, SlowLog::new(&env, LIMIT, memory))
}

/// A trace with `steps` events, made from a real one.
fn trace(steps: usize) -> Trace {
    let env: EnvRef = Arc::new(MemEnv::new(1));
    let engine = Engine::open_with_env(&env, "db").unwrap();
    let (_, mut trace) = engine.get_traced("k");
    trace.events = vec![trace.events[0]; steps];
    trace
}

fn entry(env: &MemEnv, kind: &'static str, shape: &str, ms: u64) -> Entry {
    Entry {
        id: 0,
        ended: env.now(),
        total: Duration::from_millis(ms),
        kind,
        shape: shape.into(),
        shape_cut: false,
        user: "ada".into(),
        status: Status::Ok,
        rows_scanned: 50,
        rows_returned: 2,
        request_bytes: 10,
        response_bytes: 20,
        key: None,
        key_cut: false,
        times: [1, 0, 0, 0, 0, 0, 0, 5],
        trace: None,
    }
}

/// The counters must agree with what is there, and the limit must hold.
fn check(log: &SlowLog) {
    let inner = log.lock();
    let sizes = |entries: &Entries| entries.values().map(|e| e.bytes()).sum::<usize>();
    let (mut bytes, mut named, mut named_cost) = (EMPTY_LOG + sizes(&inner.sampled), 0, 0);
    for (name, shape) in &inner.shapes {
        assert_eq!(shape.entry_bytes, sizes(&shape.entries));
        bytes += shape.entry_bytes + Shape::cost(name);
        if let Name::Shape(_) = name {
            named += 1;
            named_cost += Shape::cost(name);
        }
    }
    assert_eq!(
        (inner.bytes, inner.named, inner.named_cost),
        (bytes, named, named_cost)
    );
    assert!(bytes <= log.limit, "{bytes} over {}", log.limit);
    assert!(named <= MAX_SHAPES && named_cost <= log.limit / 2);
}

fn find<'a>(s: &'a Summary, shape: &str) -> &'a ShapeSummary {
    let found = s.shapes.iter().find(|s| s.shape == shape);
    found.unwrap_or_else(|| panic!("no {shape}"))
}

#[test]
fn slow_starts_at_the_threshold() {
    let (env, log) = log(MIN_MEMORY);
    env.advance(MIN);
    assert!(!log.is_slow(Duration::from_millis(99)));
    assert!(!log.is_slow(LIMIT - Duration::from_nanos(1)));
    assert!(log.is_slow(LIMIT));
    assert!(log.is_slow(Duration::MAX));
    let s = log.summary(Duration::ZERO);
    assert_eq!((s.requests, s.slow, s.up), (4, 2, MIN));
    assert!(s.shapes.is_empty());
}

#[test]
fn an_entry_comes_back_by_id_and_in_the_summary() {
    let (env, log) = log(MIN_MEMORY);
    let mut first = entry(&env, "GET", "GET", 300);
    first.status = Status::Error(ErrorCode::ENGINE);
    first.trace = Some(trace(3));
    first.trace.as_mut().unwrap().events.reserve(200);
    let a = log.record(first);
    let b = log.record(entry(&env, "GET", "GET", 200));
    assert!(a < 1 << 52 && b == a + 1);
    let kept = log.get(a).unwrap();
    let events = &kept.trace.as_ref().unwrap().events;
    assert_eq!(
        (events.len(), events.capacity()),
        (3, 3),
        "spare room stays"
    );
    assert!(log.get(a - 1).is_none() && log.get(b + 1).is_none());

    let s = log.summary(Duration::ZERO);
    let get = find(&s, "GET");
    assert_eq!(
        get.counts,
        Counts {
            count: 2,
            errors: 1,
            total_ns: 500_000_000,
            max_ns: 300_000_000,
            slowest: a,
            rows_scanned: 100,
            rows_returned: 4,
            times: [2, 0, 0, 0, 0, 0, 0, 10],
        }
    );
    assert_eq!(get.slowest.as_ref().unwrap().id, a);
    assert_eq!(get.recent.iter().map(|e| e.id).collect::<Vec<_>>(), [b, a]);
    check(&log);
}

#[test]
fn a_flood_drops_only_its_own_entries_and_not_its_slowest() {
    let (env, log) = log(MIN_MEMORY);
    let quiet: Vec<u64> = (0..3)
        .map(|_| log.record(entry(&env, "GET", "GET", 150)))
        .collect();
    let mut ids = vec![];
    for i in 0..10_000 {
        let ms = if i == 100 { 900 } else { 100 + i % 50 };
        ids.push(log.record(entry(&env, "SQL", "SELECT", ms)));
    }
    check(&log);
    assert!(quiet.iter().all(|id| log.get(*id).is_some()));
    assert!(log.get(ids[100]).is_some(), "the slowest");
    let kept: Vec<bool> = ids.iter().map(|id| log.get(*id).is_some()).collect();
    let first = kept.iter().skip(101).position(|k| *k).unwrap() + 101;
    assert!(first > 1000, "nothing was dropped");
    assert!(kept[first..].iter().all(|k| *k), "not the oldest first");
    assert!(kept[..first].iter().filter(|k| **k).count() == 1);
    // the counts don't need the entries
    let s = log.summary(Duration::ZERO);
    assert_eq!(find(&s, "SELECT").counts.count, 10_000);
    assert_eq!(find(&s, "SELECT").counts.max_ns, 900_000_000);
}

#[test]
fn the_slowest_is_protected_for_an_hour_only() {
    let (env, log) = log(MIN_MEMORY);
    let slowest = log.record(entry(&env, "SQL", "SELECT", 900));
    let flood = || {
        for _ in 0..10_000 {
            log.record(entry(&env, "SQL", "SELECT", 100));
        }
    };
    env.advance(MIN * 59);
    flood();
    assert!(log.get(slowest).is_some());
    env.advance(MIN * 10);
    flood();
    assert!(log.get(slowest).is_none());
}

#[test]
fn when_only_slowest_entries_are_left_the_oldest_goes() {
    let (env, log) = log(MIN_MEMORY);
    let ids: Vec<u64> = (0..200)
        .map(|i| {
            let mut e = entry(&env, "SQL", &format!("SELECT {i}"), 100);
            e.trace = Some(trace(256));
            log.record(e)
        })
        .collect();
    check(&log);
    let gone = ids.iter().take_while(|id| log.get(**id).is_none()).count();
    assert!((1..199).contains(&gone));
    assert!(ids[gone..].iter().all(|id| log.get(*id).is_some()));
    let s = log.summary(Duration::ZERO);
    assert_eq!(s.shapes.len(), 200);
    assert!(find(&s, "SELECT 0").slowest.is_none());
    assert_eq!(find(&s, "SELECT 0").counts.count, 1);
}

#[test]
fn sampled_entries_go_first_and_are_not_counted() {
    let (env, log) = log(MIN_MEMORY);
    let slow = log.record(entry(&env, "GET", "GET", 100));
    let sampled: Vec<u64> = (0..5000)
        .map(|_| log.sample(entry(&env, "GET", "GET", 1)))
        .collect();
    check(&log);
    assert!(log.get(slow).is_some());
    assert!(log.get(sampled[0]).is_none() && log.get(sampled[4999]).is_some());
    assert_eq!(find(&log.summary(HOUR), "GET").counts.count, 1);
    for _ in 0..1000 {
        log.record(entry(&env, "GET", "GET", 100));
    }
    assert!(log.get(slow).is_some());
    check(&log);
}

#[test]
fn past_the_shape_limit_new_ones_share_a_row_until_one_is_idle() {
    let (env, log) = log(8 << 20);
    for i in 0..300 {
        let kind = if i % 2 == 0 { "SQL" } else { "FIND" };
        log.record(entry(&env, kind, &format!("shape {i}"), 100));
        // only shape 0 goes idle below
        env.advance(Duration::from_millis(1));
    }
    check(&log);
    let s = log.summary(Duration::ZERO);
    assert_eq!(s.shapes.len(), 258);
    assert_eq!(find(&s, "SQL (other)").counts.count, 22);
    assert_eq!(find(&s, "FIND (other)").counts.count, 22);
    // an entry there still says what it was
    assert_eq!(find(&s, "SQL (other)").recent[0].shape, "shape 298");
    let first = find(&s, "shape 0").recent[0].id;

    env.advance(HOUR - Duration::from_millis(300));
    log.record(entry(&env, "SQL", "too early", 100));
    let s = log.summary(HOUR);
    assert!(s.shapes.iter().all(|s| s.shape != "too early"));
    assert!(log.get(first).is_some());

    env.advance(Duration::from_nanos(1));
    log.record(entry(&env, "SQL", "on time", 100));
    let s = log.summary(HOUR);
    assert_eq!(find(&s, "on time").counts.count, 1);
    assert!(s.shapes.iter().all(|s| s.shape != "shape 0"));
    assert!(log.get(first).is_none(), "its entries go with it");
    find(&s, "shape 1");
    check(&log);
}

#[test]
fn buckets_roll_over() {
    let (env, log) = log(MIN_MEMORY);
    let count = |window: Duration| {
        let s = log.summary(window);
        s.shapes.first().map_or(0, |s| s.counts.count)
    };
    for _ in 0..30 {
        log.record(entry(&env, "GET", "GET", 100));
        env.advance(MIN * 5);
    }
    // the bucket now is empty, and 12 before it have one each
    assert_eq!(count(Duration::ZERO), 12);
    assert_eq!(count(HOUR * 9), 12);
    assert_eq!(count(Duration::from_millis(1)), 1);
    assert_eq!(count(MIN * 5), 1);
    assert_eq!(count(MIN * 5 + Duration::from_nanos(1)), 2);
    assert_eq!(log.summary(MIN * 6).window, MIN * 10);
    assert_eq!(log.summary(Duration::MAX).window, HOUR);
    assert_eq!(log.summary(MIN * 6).shapes[0].recent.len(), 2);

    // a gap longer than all the buckets, back to the same place
    env.advance(MIN * 5 * BUCKETS as u32 * 2);
    assert_eq!(count(Duration::ZERO), 0);
    let late = entry(&env, "GET", "GET", 100);
    log.record(late.clone());
    assert_eq!(count(Duration::ZERO), 1);

    // recorded after its bucket was taken over: kept, not counted
    env.advance(MIN * 5 * BUCKETS as u32);
    log.record(entry(&env, "GET", "GET", 100));
    let id = log.record(late);
    assert_eq!(count(Duration::ZERO), 1);
    assert!(log.get(id).is_some());
}

#[test]
fn long_texts_and_long_traces_are_shortened() {
    let (env, log) = log(MIN_MEMORY);
    let mut e = entry(&env, "GET", &"é".repeat(2000), 100);
    e.shape.insert(0, 'x');
    e.key = Some("€".repeat(100)); // 86 would be 258 bytes
    e.user = "u".repeat(1 << 20);
    e.trace = Some(trace(5000));
    let t = e.trace.as_mut().unwrap();
    (t.dropped, t.totals.block_reads) = (7, 9);
    let id = log.record(e);
    let e = log.get(id).unwrap();
    assert_eq!((e.shape.len(), e.shape_cut), (1023, true));
    assert_eq!((e.key.as_ref().unwrap().len(), e.key_cut), (255, true));
    assert_eq!(e.user.len(), 256);
    let t = e.trace.as_ref().unwrap();
    assert_eq!((t.events.len(), t.dropped, t.op), (0, 5007, Op::Get));
    assert_eq!(t.totals.block_reads, 9);
    let s = log.summary(HOUR);
    assert_eq!((s.shapes[0].shape.len(), s.shapes[0].cut), (1023, true));

    // told apart by what isn't shown
    let long = "x".repeat(2000);
    log.record(entry(&env, "SQL", &(long.clone() + "1"), 100));
    log.record(entry(&env, "SQL", &(long + "2"), 100));
    assert_eq!(log.summary(HOUR).shapes.len(), 3);

    // a shape text too big for the log
    log.record(entry(&env, "SQL", &"y".repeat(MIN_MEMORY), 100));
    assert_eq!(find(&log.summary(HOUR), "SQL (other)").counts.count, 1);
    check(&log);
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

const KINDS: [&str; 4] = ["GET", "FIND", "SQL", "DOC_GET"];

#[test]
fn a_random_run_stays_within_the_limit_and_counts_everything() {
    let step = trace(1);
    for seed in 1..=6 {
        // a limit below the least is raised to it
        let (env, log) = log(if seed % 2 == 0 { 0 } else { 3 << 20 });
        let mut r = Rng(seed * 0x9e37_79b9);
        let mut slow = 0;
        for i in 0..8000 {
            let shape = match r.below(4) {
                0 => "busy".into(),
                1 => format!("rare {}", r.below(40)),
                2 => format!("made up {i} {}", "z".repeat(r.below(12_000) as usize)),
                _ => "x".repeat(r.below(3) as usize),
            };
            let ms = r.below(1000);
            let mut e = entry(&env, KINDS[r.below(4) as usize], &shape, ms);
            let long = r.below(600) as usize;
            e.key = (long < 300).then(|| "é".repeat(long));
            if let Some(key) = &mut e.key {
                key.reserve(r.below(1000) as usize);
            }
            if r.below(3) > 0 {
                let count = if r.below(50) == 0 { 6000 } else { r.below(257) };
                let mut t = step.clone();
                t.events = vec![step.events[0]; count as usize];
                e.trace = Some(t);
            }
            if r.below(20) == 0 {
                (e.total, e.rows_scanned) = (Duration::MAX, u64::MAX);
                e.times = [u64::MAX; CAUSES.len()];
            }
            if r.below(5) == 0 {
                log.sample(e);
            } else {
                slow += 1;
                log.record(e);
            }
            if r.below(400) == 0 {
                env.advance(MIN * r.below(90) as u32);
            }
            check(&log);
        }
        // nothing recorded in the latest bucket is missing from the counts
        env.advance(HOUR * 3);
        for _ in 0..500 {
            log.record(entry(&env, "GET", &format!("new {}", r.below(400)), 100));
        }
        let s = log.summary(HOUR);
        assert_eq!(s.shapes.iter().map(|s| s.counts.count).sum::<u64>(), 500);
        assert!(slow > 6000);
    }
}

#[test]
fn threads_record_and_read_together() {
    let (env, log) = log(MIN_MEMORY);
    let ids = Mutex::new(BTreeSet::new());
    std::thread::scope(|s| {
        for t in 0..8 {
            let (env, log, ids) = (&env, &log, &ids);
            s.spawn(move || {
                for i in 0..2000 {
                    assert!(log.is_slow(LIMIT));
                    let shape = format!("shape {}", (t + i) % 7);
                    let id = log.record(entry(env, "SQL", &shape, 100));
                    assert!(ids.lock().unwrap().insert(id), "an id was used twice");
                }
            });
        }
        for _ in 0..2 {
            s.spawn(|| {
                for _ in 0..300 {
                    for shape in log.summary(HOUR).shapes {
                        for e in shape.recent {
                            assert_eq!(e.shape, shape.shape);
                            log.get(e.id);
                        }
                    }
                }
            });
        }
    });
    check(&log);
    let s = log.summary(HOUR);
    assert_eq!((s.requests, s.slow), (16_000, 16_000));
    assert_eq!(s.shapes.iter().map(|s| s.counts.count).sum::<u64>(), 16_000);
}

#[test]
fn a_poisoned_lock_is_used_anyway() {
    let (env, log) = log(MIN_MEMORY);
    let hit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _inner = log.lock();
        panic!("on purpose");
    }));
    assert!(hit.is_err() && log.inner.is_poisoned());
    let id = log.record(entry(&env, "GET", "GET", 100));
    assert!(log.get(id).is_some());
}

/// Counts what this thread has allocated and not freed, for the one test that
/// holds the log's own sums against it. Other tests only pay for the count.
struct Counting;

thread_local! {
    static LIVE: Cell<isize> = const { Cell::new(0) };
}

fn live() -> isize {
    LIVE.get()
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        LIVE.set(LIVE.get() + l.size() as isize);
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.set(LIVE.get() - l.size() as isize);
        System.dealloc(p, l);
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

#[test]
fn the_limit_holds_by_the_allocators_count() {
    let mem = Arc::new(MemEnv::new(1));
    let env: EnvRef = mem.clone();
    let steps = trace(1);
    let entry = |shape: String, events: usize, key: usize| {
        let mut trace = steps.clone();
        trace.events = vec![steps.events[0]; events];
        let mut e = self::entry(&mem, "SQL", &shape, 100);
        e.key = Some("k".repeat(key));
        e.trace = Some(trace);
        e
    };
    for limit in [1 << 20, 8 << 20] {
        // how each entry looks, and whether the log should fill up with them
        type Make<'a> = &'a dyn Fn(usize) -> Entry;
        let runs: [(&str, Make, bool); 6] = [
            ("small, one shape", &|_| entry("a".into(), 0, 0), true),
            (
                "many shapes",
                &|i| entry(format!("{}", i % 250), 0, 0),
                true,
            ),
            ("made-up shapes", &|i| entry(format!("{i}"), 1, 9), true),
            ("long shapes", &|i| entry(format!("{i:09000}"), 0, 0), true),
            (
                "many steps",
                &|i| entry(format!("{}", i % 9), 256, 300),
                true,
            ),
            (
                "one each",
                &|i| entry(format!("{}", i.min(200)), 0, 0),
                false,
            ),
        ];
        for (what, make, fills) in runs {
            for sampled in [false, true] {
                let before = live();
                let log = SlowLog::new(&env, Duration::ZERO, limit);
                let count = if fills { 40_000 } else { 200 };
                for i in 0..count {
                    let e = make(i);
                    if sampled && i % 2 == 0 {
                        log.sample(e);
                    } else {
                        log.record(e);
                    }
                    if i % 64 == 0 || i < 300 {
                        let used = live() - before;
                        assert!(
                            used <= limit as isize,
                            "{what}: {used} of {limit} after {i}"
                        );
                    }
                }
                let used = live() - before;
                assert!(
                    !fills || used > limit as isize / 5 * 4,
                    "{what}: only {used}"
                );
                drop(log);
                assert_eq!(live(), before, "{what}: memory was lost");
            }
        }
    }
}
