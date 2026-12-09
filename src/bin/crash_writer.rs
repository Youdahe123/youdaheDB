#![allow(clippy::disallowed_methods, clippy::disallowed_types)]
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use youdaheDB::{Engine, WriteBatch};

// 16 KiB fills the 4 MiB memtable every 256 writes, so flushes happen about
// once a second. Smaller values never reach a flush before the kill lands.
const DEFAULT_VALUE_BYTES: usize = 16384;

// Derived from the index so the checker can spot a wrong value, not just a
// missing one. ASCII only, so slicing by byte length is safe.
fn value_for(i: u64, size: usize) -> String {
    let seed = format!("{i}:");
    seed.repeat(size / seed.len() + 1)[..size].to_string()
}

fn usage(message: &str) -> ! {
    eprintln!("{message}\nusage: crash_writer <data-dir> [value-bytes] [writers] [batch]");
    std::process::exit(2);
}

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next() else {
        usage("missing data directory");
    };
    let value_bytes = match args.next() {
        None => DEFAULT_VALUE_BYTES,
        Some(raw) => match raw.parse() {
            Ok(n) if n > 0 => n,
            _ => usage("value-bytes must be a positive integer"),
        },
    };

    // more than one writer exercises group commit (#18): acks then arrive out
    // of index order, each still printed only after its own put returned
    let writers = match args.next() {
        None => 1,
        Some(raw) => match raw.parse() {
            Ok(n) if n > 0 => n,
            _ => usage("writers must be a positive integer"),
        },
    };

    // batch > 1 writes that many consecutive keys per WriteBatch (#70) and
    // announces them all after `write` returns
    let batch: u64 = match args.next() {
        None => 1,
        Some(raw) => match raw.parse() {
            Ok(n) if n > 0 => n,
            _ => usage("batch must be a positive integer"),
        },
    };

    let db = Engine::open(&dir)?;
    let next = AtomicU64::new(0);

    // Exiting non-zero on error lets the parent tell a crash from a kill.
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..writers)
            .map(|_| {
                s.spawn(|| -> io::Result<()> {
                    loop {
                        let first = next.fetch_add(batch, Ordering::Relaxed);
                        let keys = first..first + batch;
                        if batch == 1 {
                            db.put(&format!("key:{first}"), &value_for(first, value_bytes))?;
                        } else {
                            let mut b = WriteBatch::new();
                            for i in keys.clone() {
                                b.put(&format!("key:{i}"), &value_for(i, value_bytes));
                            }
                            db.write(b)?;
                        }
                        // Announce only after the write returns. println!
                        // flushes on the newline and holds the stdout lock for
                        // the line; a BufWriter here would strand acks when
                        // SIGKILL lands. A batch is one line, so the harness
                        // never sees half of one.
                        let line: Vec<String> = keys.map(|i| format!("key:{i}")).collect();
                        println!("{}", line.join(" "));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("writer thread panicked")?;
        }
        Ok(())
    })
}
