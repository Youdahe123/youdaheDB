#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
//! Benchmark harness (#14): throughput, latency percentiles, and write / space
//! amplification for a configurable, deterministic workload.
//!
//!   cargo run --release --bin bench -- --ops 100000 --keys 10000 --read-pct 90 --dist zipfian
//!
//! The same workload can be pointed at Redis for comparison, one request at a
//! time over a single loopback connection:
//!
//!   cargo run --release --bin bench -- --target redis --redis 127.0.0.1:6379
//!
//! Every run with the same flags issues exactly the same keys and values in the
//! same order: the generator is seeded, never clock or OS random.

use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Instant;

use youdaheDB::Engine;

struct Config {
    ops: usize,
    keys: usize,
    value_size: usize,
    read_pct: u64,
    zipfian: bool,
    seed: u64,
    target: String,
    redis: String,
    dir: Option<PathBuf>,
    trace: bool,
}

fn usage() -> ! {
    eprintln!(
        "usage: bench [--ops N] [--keys N] [--value-size BYTES] [--read-pct 0-100]\n\
         \x20            [--dist uniform|zipfian] [--seed N] [--dir PATH]\n\
         \x20            [--target youdahedb|redis] [--redis HOST:PORT] [--trace on|off]"
    );
    std::process::exit(2)
}

fn parse_args() -> Config {
    let mut c = Config {
        ops: 100_000,
        keys: 10_000,
        value_size: 100,
        read_pct: 50,
        zipfian: false,
        seed: 42,
        target: "youdahedb".into(),
        redis: "127.0.0.1:6379".into(),
        dir: None,
        trace: false,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let val = args.get(i + 1).cloned().unwrap_or_else(|| usage());
        let num = || val.parse::<usize>().unwrap_or_else(|_| usage());
        match args[i].as_str() {
            "--ops" => c.ops = num(),
            "--keys" => c.keys = num(),
            "--value-size" => c.value_size = num(),
            "--read-pct" => c.read_pct = num().min(100) as u64,
            "--seed" => c.seed = num() as u64,
            "--dist" => match val.as_str() {
                "uniform" => c.zipfian = false,
                "zipfian" => c.zipfian = true,
                _ => usage(),
            },
            "--target" => match val.as_str() {
                "youdahedb" | "redis" => c.target = val,
                _ => usage(),
            },
            "--redis" => c.redis = val,
            "--trace" => match val.as_str() {
                "on" => c.trace = true,
                "off" => c.trace = false,
                _ => usage(),
            },
            "--dir" => c.dir = Some(PathBuf::from(val)),
            _ => usage(),
        }
        i += 2;
    }
    if c.keys == 0 || c.ops == 0 || (c.trace && c.target == "redis") {
        usage();
    }
    c
}

/// SplitMix64: tiny, fast, and fully determined by its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// uniform in [0, 1)
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// YCSB's ScrambledZipfianGenerator: zipfian ranks (Gray et al., "Quickly
/// generating billion-record synthetic databases", theta 0.99) drawn over
/// YCSB's fixed 10^10 item space, then hashed into the keyspace, so the hot keys
/// are spread out and the skew matches YCSB's for any key count.
struct Zipfian {
    n: u64,
    theta: f64,
    alpha: f64,
    zetan: f64,
    eta: f64,
}

impl Zipfian {
    // YCSB's precomputed zeta(10^10, 0.99), ScrambledZipfianGenerator.ZETAN
    const ITEMS: u64 = 10_000_000_000;
    const ZETAN: f64 = 26.469_028_201_783_02;

    fn new(keys: u64) -> Self {
        let theta = 0.99;
        let zeta2 = 1.0 + 0.5f64.powf(theta);
        let n = Self::ITEMS;
        Zipfian {
            n: keys,
            theta,
            alpha: 1.0 / (1.0 - theta),
            zetan: Self::ZETAN,
            eta: (1.0 - (2.0 / n as f64).powf(1.0 - theta)) / (1.0 - zeta2 / Self::ZETAN),
        }
    }

    fn sample(&self, rng: &mut Rng) -> u64 {
        let u = rng.unit();
        let uz = u * self.zetan;
        let rank = if uz < 1.0 {
            0
        } else if uz < 1.0 + 0.5f64.powf(self.theta) {
            1
        } else {
            ((Self::ITEMS as f64) * (self.eta * u - self.eta + 1.0).powf(self.alpha)) as u64
        };
        fnv(rank) % self.n
    }
}

fn fnv(x: u64) -> u64 {
    x.to_le_bytes()
        .iter()
        .fold(0xCBF2_9CE4_8422_2325u64, |h, &b| {
            (h ^ b as u64).wrapping_mul(0x0100_0000_01B3)
        })
}

fn key(i: u64) -> String {
    format!("user{i:010}")
}

fn value(rng: &mut Rng, size: usize) -> String {
    (0..size)
        .map(|_| (b'a' + rng.below(26) as u8) as char)
        .collect()
}

/// The two systems behind one interface, so they run the identical workload.
trait Store {
    fn put(&mut self, k: &str, v: &str) -> io::Result<()>;
    fn get(&mut self, k: &str) -> io::Result<Option<String>>;
}

impl Store for Engine {
    fn put(&mut self, k: &str, v: &str) -> io::Result<()> {
        Engine::put(self, k, v)
    }
    fn get(&mut self, k: &str) -> io::Result<Option<String>> {
        Engine::get(self, k)
    }
}

/// Minimal RESP client: one request, wait for its reply, repeat.
struct Redis {
    w: TcpStream,
    r: BufReader<TcpStream>,
}

impl Redis {
    fn connect(addr: &str) -> io::Result<Self> {
        let w = TcpStream::connect(addr)?;
        w.set_nodelay(true)?;
        let r = BufReader::new(w.try_clone()?);
        Ok(Redis { w, r })
    }

    fn command(&mut self, parts: &[&str]) -> io::Result<Option<String>> {
        let mut req = format!("*{}\r\n", parts.len());
        for p in parts {
            req.push_str(&format!("${}\r\n{p}\r\n", p.len()));
        }
        self.w.write_all(req.as_bytes())?;
        self.reply()
    }

    fn reply(&mut self) -> io::Result<Option<String>> {
        let mut line = String::new();
        self.r.read_line(&mut line)?;
        let line = line.trim_end();
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
        match line.as_bytes().first() {
            Some(b'+') | Some(b':') => Ok(Some(line[1..].to_string())),
            Some(b'-') => Err(io::Error::other(line[1..].to_string())),
            Some(b'$') => {
                let len: i64 = line[1..].parse().map_err(|_| bad("bad bulk length"))?;
                if len < 0 {
                    return Ok(None);
                }
                let mut buf = vec![0u8; len as usize + 2];
                io::Read::read_exact(&mut self.r, &mut buf)?;
                buf.truncate(len as usize);
                String::from_utf8(buf)
                    .map(Some)
                    .map_err(|_| bad("non-utf8 value"))
            }
            Some(b'*') => {
                let n: i64 = line[1..].parse().map_err(|_| bad("bad array length"))?;
                let mut items = Vec::new();
                for _ in 0..n.max(0) {
                    items.extend(self.reply()?);
                }
                Ok(Some(items.join(" ")))
            }
            _ => Err(bad("unexpected reply")),
        }
    }
}

impl Store for Redis {
    fn put(&mut self, k: &str, v: &str) -> io::Result<()> {
        self.command(&["SET", k, v]).map(|_| ())
    }
    fn get(&mut self, k: &str) -> io::Result<Option<String>> {
        self.command(&["GET", k])
    }
}

fn percentile(sorted: &[u64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() - 1) as f64 * p / 100.0).round() as usize;
    sorted[i] as f64 / 1000.0
}

fn latency_line(name: &str, mut ns: Vec<u64>) {
    ns.sort_unstable();
    println!(
        "  {name:<6} {:>9} ops   p50 {:>9.2} µs   p95 {:>9.2} µs   p99 {:>9.2} µs   max {:>10.2} µs",
        ns.len(),
        percentile(&ns, 50.0),
        percentile(&ns, 95.0),
        percentile(&ns, 99.0),
        ns.last().copied().unwrap_or(0) as f64 / 1000.0,
    );
}

fn dir_size(dir: &Path) -> io::Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(dir)? {
        let meta = entry?.metadata()?;
        if meta.is_file() {
            total += meta.len();
        }
    }
    Ok(total)
}

fn main() -> io::Result<()> {
    let c = parse_args();
    let dist = if c.zipfian {
        "zipfian(0.99)"
    } else {
        "uniform"
    };
    println!(
        "workload: {} ops, {} keys, {} B values, {}% reads, {dist}, seed {}",
        c.ops, c.keys, c.value_size, c.read_pct, c.seed
    );

    let mut temp_dir = None;
    let (mut store, engine): (Box<dyn Store>, Option<(Engine, PathBuf)>) = if c.target == "redis" {
        let mut redis = Redis::connect(&c.redis)?;
        let fsync = redis
            .command(&["CONFIG", "GET", "appendfsync"])?
            .unwrap_or_default();
        let aof = redis
            .command(&["CONFIG", "GET", "appendonly"])?
            .unwrap_or_default();
        println!("target:   redis at {} ({aof}, {fsync})", c.redis);
        redis.command(&["FLUSHALL"])?;
        (Box::new(redis), None)
    } else {
        let dir = c.dir.clone().unwrap_or_else(|| {
            let d = std::env::temp_dir().join(format!("youdahedb-bench-{}", std::process::id()));
            temp_dir = Some(d.clone());
            d
        });
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        let db = Engine::open(dir.to_str().expect("utf-8 path"))?;
        println!("target:   youdaheDB embedded, {}", dir.display());
        (Box::new(db.clone()), Some((db, dir)))
    };

    // one stream per role, so changing the value size or read ratio never
    // changes which keys are touched
    let mut keys = Rng(c.seed);
    let mut ops = Rng(c.seed ^ 0x6F70_7300);
    let mut vals = Rng(c.seed ^ 0x7661_6C00);

    // load: every key once, in order, so reads in the run phase always hit
    let start = Instant::now();
    for i in 0..c.keys as u64 {
        let v = value(&mut vals, c.value_size);
        store.put(&key(i), &v)?;
    }
    let load = start.elapsed().as_secs_f64();
    println!(
        "\nload:     {} writes in {load:.2}s = {:.0} ops/s",
        c.keys,
        c.keys as f64 / load
    );

    // run: the measured mix
    let zipf = c.zipfian.then(|| Zipfian::new(c.keys as u64));
    let (mut reads, mut writes) = (Vec::new(), Vec::new());
    let (mut traced, mut traced_writes) = (Vec::new(), Vec::new());
    let mut misses = 0usize;
    let start = Instant::now();
    for _ in 0..c.ops {
        let k = key(match &zipf {
            Some(z) => z.sample(&mut keys),
            None => keys.below(c.keys as u64),
        });
        if ops.below(100) < c.read_pct {
            // --trace on: every key is read both ways, taking turns at going
            // first, since the second read finds everything warm
            let db = engine.as_ref().filter(|_| c.trace).map(|(db, _)| db);
            let mut read_traced = || -> io::Result<()> {
                if let Some(db) = db {
                    let t = Instant::now();
                    let (value, trace) = db.get_traced(&k);
                    traced.push(t.elapsed().as_nanos() as u64);
                    value?;
                    std::hint::black_box(trace);
                }
                Ok(())
            };
            let traced_first = reads.len() % 2 == 1;
            if traced_first {
                read_traced()?;
            }
            let t = Instant::now();
            let found = store.get(&k)?;
            reads.push(t.elapsed().as_nanos() as u64);
            if !traced_first {
                read_traced()?;
            }
            misses += found.is_none() as usize;
        } else {
            let v = value(&mut vals, c.value_size);
            // --trace on: every write is done both ways, as for reads
            let db = engine.as_ref().filter(|_| c.trace).map(|(db, _)| db);
            let mut write_traced = || -> io::Result<()> {
                if let Some(db) = db {
                    let t = Instant::now();
                    let (result, trace) = db.put_traced(&k, &v);
                    traced_writes.push(t.elapsed().as_nanos() as u64);
                    result?;
                    std::hint::black_box(trace);
                }
                Ok(())
            };
            let traced_first = writes.len() % 2 == 1;
            if traced_first {
                write_traced()?;
            }
            let t = Instant::now();
            store.put(&k, &v)?;
            writes.push(t.elapsed().as_nanos() as u64);
            if !traced_first {
                write_traced()?;
            }
        }
    }
    let run = start.elapsed().as_secs_f64();
    println!(
        "run:      {} ops in {run:.2}s = {:.0} ops/s",
        c.ops,
        c.ops as f64 / run
    );
    latency_line("read", reads);
    if c.trace {
        latency_line("traced", traced);
    }
    latency_line("write", writes);
    if c.trace {
        latency_line("traced", traced_writes);
    }
    if misses > 0 {
        println!("  WARNING: {misses} reads missed a key that was loaded");
    }
    drop(store);

    if let Some((db, dir)) = engine {
        let s = db.stats()?;
        let live = c.keys as u64 * (key(0).len() + c.value_size) as u64;
        println!("\namplification (youdaheDB)");
        println!(
            "  write:  {:.2}x  ({} logical bytes -> {} WAL + {} flushed + {} compacted, {} flushes)",
            s.write_amplification(),
            s.logical_bytes,
            s.wal_bytes,
            s.flush_bytes,
            s.compaction_bytes,
            s.flushes
        );
        let before = dir_size(&dir)?;
        db.compact()?;
        let after = dir_size(&dir)?;
        let s = db.stats()?;
        println!(
            "          {:.2}x counting a final full compaction ({} compacted)",
            s.write_amplification(),
            s.compaction_bytes
        );
        println!(
            "  space:  {:.2}x before compaction ({before} bytes on disk), {:.2}x after ({after} bytes), live data {live} bytes",
            before as f64 / live as f64,
            after as f64 / live as f64,
        );
        println!(
            "  index:  {} bytes of sparse index in memory for {} bytes of tables",
            s.index_memory_bytes, s.sstable_bytes
        );
        drop(db);
        if let Some(d) = temp_dir {
            std::fs::remove_dir_all(d)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_same_workload() {
        let (mut a, mut b) = (Rng(7), Rng(7));
        let z = Zipfian::new(1000);
        for _ in 0..1000 {
            assert_eq!(z.sample(&mut a), z.sample(&mut b));
        }
        assert_eq!(value(&mut a, 32), value(&mut b, 32));
    }

    // zipfian(0.99) over 1000 keys: in range, and heavily skewed toward a few
    #[test]
    fn zipfian_is_in_range_and_skewed() {
        let n = 1000;
        let z = Zipfian::new(n);
        let mut rng = Rng(1);
        let mut counts = vec![0u32; n as usize];
        for _ in 0..100_000 {
            counts[z.sample(&mut rng) as usize] += 1;
        }
        counts.sort_unstable_by(|a, b| b.cmp(a));
        let top10: u32 = counts[..10].iter().sum();
        // uniform would put ~1% in the top 10 keys; YCSB's zipfian puts ~10%+
        assert!(top10 > 8_000, "top 10 keys got {top10} of 100000");
        assert!(counts.iter().filter(|&&c| c > 0).count() > 500);
    }

    // the key sequence depends only on the seed, never on the value size
    #[test]
    fn key_stream_is_independent_of_other_flags() {
        let z = Zipfian::new(1000);
        let mut a = Rng(3);
        let mut b = Rng(3);
        let mut vals = Rng(3 ^ 0x7661_6C00);
        for _ in 0..100 {
            let _ = value(&mut vals, 4096); // another stream, consumed heavily
            assert_eq!(z.sample(&mut a), z.sample(&mut b));
        }
    }
}
