//! Security tests for backup and restore (#48): hostile backup folders,
//! links and special files, destinations, and what a backup gives away.
//! Every call that could hang runs in a child process with a deadline.
#![cfg(unix)]
#![allow(clippy::disallowed_methods, clippy::disallowed_types)]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use youdaheDB::backup::{restore, verify};
use youdaheDB::crypto::sha256;
use youdaheDB::env::std_env;
use youdaheDB::Engine;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ydb-sec-backup-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Dir(path)
    }
    fn at(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn signed(body: &str) -> String {
    format!("{body}sha256 {}\n", hex(&sha256(body.as_bytes())))
}

/// A database with one flushed table at `db` and a backup of it at `b`.
fn backed_up(d: &Dir) -> Engine {
    let db = Engine::open(&d.at("db")).unwrap();
    for i in 0..200 {
        db.put(&format!("key{i:04}"), &format!("value{i:04}"))
            .unwrap();
    }
    db.backup(&d.at("b")).unwrap();
    db
}

fn table_of(backup: &str) -> PathBuf {
    let mut all: Vec<_> = fs::read_dir(Path::new(backup).join("tables"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    all.sort();
    all.remove(0)
}

fn cli(args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_youdahedb-server"));
    c.args(args).stdin(Stdio::null());
    c
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn rss_mib(pid: u32) -> u64 {
    let out = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse::<u64>()
        .unwrap_or(0)
        / 1024
}

/// Runs the server binary; Err says how it misbehaved. It is killed at
/// `secs`, or when it holds over 1 GiB.
fn bounded(args: &[&str], secs: u64) -> Result<Option<i32>, String> {
    let mut c = Killed(
        cli(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let start = Instant::now();
    loop {
        if let Some(status) = c.0.try_wait().unwrap() {
            return Ok(status.code());
        }
        let rss = rss_mib(c.0.id());
        if rss > 1024 {
            return Err(format!("{rss} MiB in use after {:?}", start.elapsed()));
        }
        if start.elapsed() > Duration::from_secs(secs) {
            return Err(format!("still running after {secs} s, {rss} MiB in use"));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn mkfifo(path: &Path) {
    assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
}

// A device's length is 0, so a cap on the length alone wouldn't stop it.
#[test]
fn a_backup_list_that_is_a_device_is_refused() {
    let d = Dir::new();
    fs::create_dir_all(d.at("b/tables")).unwrap();
    symlink("/dev/zero", d.at("b/BACKUP")).unwrap();
    let r = bounded(&["--check-backup", &d.at("b")], 10);
    assert_eq!(r, Ok(Some(1)));
}

#[test]
fn a_backup_list_that_is_a_fifo_is_refused() {
    let d = Dir::new();
    fs::create_dir_all(d.at("b/tables")).unwrap();
    mkfifo(Path::new(&d.at("b/BACKUP")));
    let r = bounded(&["--check-backup", &d.at("b")], 5);
    assert_eq!(r, Ok(Some(1)));
}

// The list says how big a table is, but the copy reads until end of file.
#[test]
fn a_table_that_is_a_device_is_refused() {
    let d = Dir::new();
    drop(backed_up(&d));
    let table = table_of(&d.at("b"));
    fs::remove_file(&table).unwrap();
    symlink("/dev/zero", &table).unwrap();
    let r = bounded(&["--dir", &d.at("new"), "--restore", &d.at("b")], 5);
    assert_eq!(r, Ok(Some(1)));
}

// 10 bytes of real disk for the sender, minutes of hashing for the checker.
#[test]
fn a_table_longer_than_its_listed_size_is_not_read_to_the_end() {
    let d = Dir::new();
    drop(backed_up(&d));
    let f = fs::OpenOptions::new()
        .write(true)
        .open(table_of(&d.at("b")))
        .unwrap();
    f.set_len(1 << 40).unwrap();
    drop(f);
    let r = bounded(&["--check-backup", &d.at("b")], 5);
    assert_eq!(r, Ok(Some(1)));
}

// A table edited and listed again with its new SHA-256 matches
// the checksums; only reading the records shows the damage.
#[test]
fn check_reads_every_record_not_just_the_checksums() {
    let d = Dir::new();
    drop(backed_up(&d));
    let table = table_of(&d.at("b"));
    let mut bytes = fs::read(&table).unwrap();
    let at = bytes.windows(9).position(|w| w == b"value0100").unwrap();
    let old = hex(&sha256(&bytes));
    bytes[at] ^= 1;
    fs::write(&table, &bytes).unwrap();
    let list = fs::read_to_string(d.at("b/BACKUP")).unwrap();
    let body = &list[..list.rfind("sha256 ").unwrap()];
    let body = body.replace(&old, &hex(&sha256(&bytes)));
    fs::write(d.at("b/BACKUP"), signed(&body)).unwrap();

    let env = std_env();
    let checked = verify(&env, &d.at("b"));
    if checked.is_ok() {
        restore(&env, &d.at("b"), &d.at("new")).unwrap();
        let db = Engine::open(&d.at("new")).unwrap();
        // never wrong data, at least
        let e = db.get("key0100").unwrap_err();
        panic!("the check said intact, and then: {e}");
    }
}

// Links and `..` lead to the same directory under another name.
#[test]
fn a_backup_inside_the_database_is_refused_however_it_is_spelled() {
    let d = Dir::new();
    let db = Engine::open(&d.at("db")).unwrap();
    db.put("k", "v").unwrap();
    assert!(db.backup(&d.at("db/bk")).is_err(), "the plain spelling");
    fs::create_dir(d.at("other")).unwrap();
    symlink(d.at("db"), d.at("link")).unwrap();
    let dotted = db.backup(&d.at("other/../db/bk1"));
    let linked = db.backup(&d.at("link/bk2"));
    // out of a folder that doesn't exist yet, then through the link
    let climbed = db.backup(&d.at("new/../link/bk4"));
    drop(db);
    let relative = cli(&["--dir", "./db", "--backup", "db/bk3"])
        .current_dir(&d.0)
        .output()
        .unwrap();
    // whatever was made, the database must still open and be whole
    let db = Engine::open(&d.at("db")).unwrap();
    assert_eq!(db.get("k").unwrap().as_deref(), Some("v"));
    let accepted = [
        dotted.is_ok(),
        linked.is_ok(),
        climbed.is_ok(),
        relative.status.success(),
    ];
    assert_eq!(accepted, [false; 4], "[dots, symlink, climbed, ./db vs db]");
}

// Tables hold old versions until a compaction drops them.
#[test]
fn the_docs_say_a_backup_can_hold_deleted_values() {
    let d = Dir::new();
    let db = Engine::open(&d.at("db")).unwrap();
    db.put("api_token", "SECRET-7f3a-SECRET").unwrap();
    db.flush().unwrap();
    db.delete("api_token").unwrap();
    db.backup(&d.at("b")).unwrap();
    assert_eq!(db.get("api_token").unwrap(), None);
    let held = fs::read_dir(d.at("b/tables")).unwrap().any(|e| {
        let bytes = fs::read(e.unwrap().path()).unwrap();
        bytes.windows(18).any(|w| w == b"SECRET-7f3a-SECRET")
    });
    let docs = include_str!("../docs/backup.md").to_lowercase();
    assert!(!held || docs.contains("deleted"), "held, undocumented");
}

#[test]
fn forged_lists_are_refused_and_nothing_is_made() {
    let d = Dir::new();
    drop(backed_up(&d));
    let list = fs::read_to_string(d.at("b/BACKUP")).unwrap();
    let body = &list[..list.rfind("sha256 ").unwrap()];
    let line = body.lines().find(|l| l.starts_with("table ")).unwrap();
    let parts: Vec<&str> = line.split(' ').collect();
    let (id, level, size, sum) = (parts[1], parts[2], parts[3], parts[4]);
    let outside = d.at("outside");
    let with = |l: String| signed(&body.replace(line, &l));
    let max = u64::MAX;
    let forged = [
        with(format!("table ../../outside {level} {size} {sum}")),
        with(format!("table {outside} {level} {size} {sum}")),
        with(format!("table {id} {level} {max} {sum}")),
        with(format!("table {id} {level} {max}0 {sum}")),
        with(format!("table {id} 255 {size} {sum}")),
        with(format!("table {id} 256 {size} {sum}")),
        with(format!("table {max} {level} {size} {sum}")),
        with(format!("table {id} {level} {size} ")),
        with(format!("table {id} {level} {size} {}", sum.to_uppercase())),
        with(format!("{line}\n{line}")),
        with(format!("{line}\ntable +{id} {level} {size} {sum}")),
        with(format!("{line}\ntable 00{id} {level} {size} {sum}")),
        with(format!("{line}\n")),
        with(format!("{line}\0")),
        format!("{list}{list}"),
        list.replace("sha256 ", "sha256  "),
        list.trim_end().to_owned(),
    ];
    let env = std_env();
    for text in &forged {
        fs::write(d.at("b/BACKUP"), text).unwrap();
        assert!(verify(&env, &d.at("b")).is_err(), "accepted {text:?}");
        assert!(restore(&env, &d.at("b"), &d.at("new")).is_err());
        assert!(!Path::new(&d.at("new")).exists(), "made dest: {text:?}");
        assert!(!Path::new(&outside).exists());
    }
    // over the cap by its length, sparse
    let f = fs::File::create(d.at("b/BACKUP")).unwrap();
    f.set_len(1 << 40).unwrap();
    drop(f);
    let r = bounded(&["--check-backup", &d.at("b")], 10);
    assert_eq!(r, Ok(Some(1)));
    // a missing table, and one that is a folder
    fs::write(d.at("b/BACKUP"), &list).unwrap();
    let table = table_of(&d.at("b"));
    fs::remove_file(&table).unwrap();
    assert!(verify(&env, &d.at("b")).is_err());
    fs::create_dir(&table).unwrap();
    assert!(verify(&env, &d.at("b")).is_err());
}

fn everything(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut all = Vec::new();
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            all.extend(everything(&p));
        } else {
            all.push((p.clone(), fs::read(&p).unwrap()));
        }
    }
    all.sort();
    all
}

#[test]
fn neither_command_writes_over_anything_even_through_a_link() {
    let d = Dir::new();
    drop(backed_up(&d));
    symlink(d.at("db"), d.at("link")).unwrap();
    let (db, b) = (d.at("db"), d.at("b"));
    let before = (everything(Path::new(&db)), everything(Path::new(&b)));
    let env = std_env();
    for dest in [d.at("db"), d.at("link"), d.at("b"), d.at("b/tables")] {
        assert!(restore(&env, &b, &dest).is_err(), "restored to {dest}");
    }
    // a file, and a link to nothing
    fs::write(d.at("file"), "mine").unwrap();
    symlink(d.at("nowhere"), d.at("dangling")).unwrap();
    assert!(restore(&env, &b, &d.at("file")).is_err());
    assert!(restore(&env, &b, &d.at("dangling")).is_err());
    assert_eq!(fs::read(d.at("file")).unwrap(), b"mine");
    assert!(!Path::new(&d.at("nowhere")).exists());
    // names planted in the destination, which the copy would write through
    for name in ["MANIFEST", "MANIFEST.tmp", "sst-000001.sst", "BACKUP.tmp"] {
        let dest = d.at(&format!("planted-{name}"));
        fs::create_dir(&dest).unwrap();
        symlink(d.at("file"), Path::new(&dest).join(name)).unwrap();
        assert!(restore(&env, &b, &dest).is_err(), "{name}");
    }
    assert_eq!(fs::read(d.at("file")).unwrap(), b"mine");
    let after = (everything(Path::new(&db)), everything(Path::new(&b)));
    assert!(before == after, "something was changed");
}

// The loser of a race for one folder must not delete the winner's files.
#[test]
fn backups_racing_for_one_folder_leave_one_whole_backup() {
    let d = Dir::new();
    let db = backed_up(&d);
    for round in 0..15 {
        let dest = d.at(&format!("race{round}"));
        let won: usize = std::thread::scope(|s| {
            let all: Vec<_> = (0..4)
                .map(|t| {
                    let (db, dest) = (&db, &dest);
                    s.spawn(move || {
                        db.put(&format!("r{round}t{t}"), "x").unwrap();
                        db.backup(dest).is_ok() as usize
                    })
                })
                .collect();
            all.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert_eq!(won, 1, "round {round}");
        verify(&std_env(), &dest).unwrap();
    }
}

fn text(o: Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

// What a backup gives away: no credentials, and permissions as documented.
#[test]
fn a_backup_has_no_logins_and_the_documented_permissions() {
    let d = Dir::new();
    drop(backed_up(&d));
    // the worst place for the users file: inside the data directory
    let line = "alice:VERIFIER-SECRET\n";
    fs::write(d.at("db/users"), line).unwrap();
    let o = cli(&["--dir", &d.at("db"), "--backup", &d.at("b2")])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", text(o));
    for (path, bytes) in everything(Path::new(&d.at("b2"))) {
        assert!(!bytes.windows(8).any(|w| w == b"VERIFIER"), "{path:?}");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        println!("{:o} {}", mode, path.display());
        assert_eq!(mode & 0o022, 0, "writable by others: {path:?}");
    }
    let docs = include_str!("../docs/backup.md");
    assert!(docs.contains("Logins are not in a backup"));
    assert!(docs.contains("not encrypted"));
}
