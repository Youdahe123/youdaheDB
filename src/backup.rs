//! Backup and restore (#48).
//!
//! A table file never changes once it is written, so a backup is a flush and
//! then a copy of every live table. Reads and writes carry on while it runs:
//! the tables are pinned (`Pins`), so a compaction that replaces one leaves
//! its file alone until the copy is done.
//!
//! ```text
//! backup/
//!   BACKUP              what is in the backup; written last
//!   LOCK                held while the backup is being written
//!   tables/000007.table
//! ```
//!
//! `BACKUP` is text: every table with its level, size and SHA-256, and a
//! SHA-256 of the lines above it. A directory without one is not a backup,
//! which is how a backup that was cut short is told from a finished one.
//!
//! The copies have names of their own, so a server pointed at a backup by
//! mistake doesn't take them for a database's tables and start changing them.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::crypto::Sha256;
use crate::env::{install_tmp, tmp_path, write_tmp, EnvFile, EnvLock, EnvRef};
use crate::lsm::{sst_name, unlink_inputs};
use crate::manifest::{Manifest, Version, MANIFEST_NAME, MAX_LEVEL};
use crate::sstable::SSTable;

pub(crate) const BACKUP_NAME: &str = "BACKUP";
// a line is about 100 bytes, so this is over half a million tables
const MAX_LIST: u64 = 64 << 20;
const TABLES: &str = "tables";
const LOCK: &str = "LOCK";
const FIRST_LINE: &str = "youdahedb-backup 1";
const COPY_BUFFER: usize = 256 * 1024;

/// What a backup holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupInfo {
    pub tables: usize,
    pub bytes: u64,
}

// ── pins ──

/// Table files a backup is still copying. A compaction asks before deleting
/// its inputs; one that is pinned is deleted by the last pin to go instead.
/// If the process dies first, the next open deletes it like any other table
/// the manifest no longer lists.
#[derive(Default)]
pub(crate) struct Pins(Mutex<PinState>);

#[derive(Default)]
struct PinState {
    held: HashMap<PathBuf, usize>,
    // replaced by a compaction while pinned
    dead: Vec<PathBuf>,
}

impl Pins {
    // the state is consistent between any two statements, so a panic
    // elsewhere is no reason to stop
    fn state(&self) -> MutexGuard<'_, PinState> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Called with the tree locked for writing, for tables that just left
    /// the live set: returns the ones to delete now and keeps the rest for
    /// later. Pins are only taken on live tables, with the tree locked for
    /// reading, so a table that is let go here can't be pinned afterwards.
    pub(crate) fn retire(&self, paths: Vec<PathBuf>) -> Vec<PathBuf> {
        let mut state = self.state();
        let (pinned, free): (Vec<_>, Vec<_>) = paths
            .into_iter()
            .partition(|path| state.held.contains_key(path));
        state.dead.extend(pinned);
        free
    }
}

/// The live tables at one moment, kept on disk until this is dropped.
pub(crate) struct Snapshot {
    env: EnvRef,
    dir: PathBuf,
    pins: Arc<Pins>,
    tables: Vec<SnapshotTable>,
    next: u64,
    log: u64,
}

pub(crate) struct SnapshotTable {
    pub(crate) id: u64,
    pub(crate) level: u8,
    pub(crate) path: PathBuf,
    pub(crate) size: u64,
}

impl Snapshot {
    /// The caller holds the tree's lock, so `tables` is the live set.
    pub(crate) fn pin(
        env: EnvRef,
        dir: PathBuf,
        pins: Arc<Pins>,
        tables: Vec<SnapshotTable>,
        version: &Version,
    ) -> Snapshot {
        let mut state = pins.state();
        for table in &tables {
            *state.held.entry(table.path.clone()).or_insert(0) += 1;
        }
        drop(state);
        Snapshot {
            env,
            dir,
            pins,
            tables,
            next: version.next,
            log: version.log,
        }
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        let mut state = self.pins.state();
        for table in &self.tables {
            if let Some(count) = state.held.get_mut(&table.path) {
                *count -= 1;
                if *count == 0 {
                    state.held.remove(&table.path);
                }
            }
        }
        let PinState { held, dead } = &mut *state;
        let (keep, free): (Vec<_>, Vec<_>) = std::mem::take(dead)
            .into_iter()
            .partition(|path| held.contains_key(path));
        *dead = keep;
        drop(state);
        if !free.is_empty() {
            unlink_inputs(&self.env, &self.dir, &free);
        }
    }
}

// ── the BACKUP file ──

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    id: u64,
    level: u8,
    size: u64,
    sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Contents {
    // the first table id not used yet
    next: u64,
    // the oldest log segment with writes that aren't in these tables
    log: u64,
    tables: Vec<Entry>,
}

fn hex(digest: &[u8]) -> String {
    digest.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

impl Contents {
    fn encode(&self) -> String {
        let mut text = format!("{FIRST_LINE}\nnext {}\nlog {}\n", self.next, self.log);
        for t in &self.tables {
            let _ = writeln!(text, "table {} {} {} {}", t.id, t.level, t.size, t.sha256);
        }
        let sum = hex(&crate::crypto::sha256(text.as_bytes()));
        let _ = writeln!(text, "sha256 {sum}");
        text
    }

    // Strict, like the manifest: anything unexpected is an error. The
    // checksum is read first, so later errors mean a newer format or a bug,
    // not damage.
    fn parse(text: &str) -> Result<Contents, String> {
        if !text.starts_with("youdahedb-backup ") {
            return Err("not a youdaheDB backup".into());
        }
        let body_end = text
            .strip_suffix('\n')
            .and_then(|t| t.rfind('\n'))
            .map(|at| at + 1)
            .ok_or("cut short")?;
        let (body, last) = text.split_at(body_end);
        let sum = last.trim_end_matches('\n').strip_prefix("sha256 ");
        if sum != Some(hex(&crate::crypto::sha256(body.as_bytes())).as_str()) {
            return Err("its checksum doesn't match".into());
        }
        let mut lines = body.lines();
        if lines.next() != Some(FIRST_LINE) {
            return Err("made by a newer version of youdaheDB".into());
        }
        let num = |s: &str| s.parse::<u64>().map_err(|_| format!("bad number {s:?}"));
        let mut field = |name: &str| {
            let line = lines.next().unwrap_or_default();
            match line.split_once(' ') {
                Some((verb, value)) if verb == name => num(value),
                _ => Err(format!("expected {name:?}, found {line:?}")),
            }
        };
        let next = field("next")?;
        let log = field("log")?;
        // room for the numbers still to be handed out
        if next.max(log) > u64::MAX / 2 {
            return Err("a number is out of range".into());
        }
        let mut tables = Vec::new();
        let mut seen = BTreeMap::new();
        for line in lines {
            let parts: Vec<&str> = line.split(' ').collect();
            let ["table", id, level, size, sha256] = parts[..] else {
                return Err(format!("unexpected line {line:?}"));
            };
            let level = u8::try_from(num(level)?)
                .ok()
                .filter(|&level| level <= MAX_LEVEL)
                .ok_or_else(|| format!("bad level in {line:?}"))?;
            let entry = Entry {
                id: num(id)?,
                level,
                size: num(size)?,
                sha256: sha256.to_owned(),
            };
            if entry.id >= next || seen.insert(entry.id, level).is_some() {
                return Err(format!("table {} is repeated or out of range", entry.id));
            }
            tables.push(entry);
        }
        Ok(Contents { next, log, tables })
    }

    fn read(env: &EnvRef, dir: &Path) -> io::Result<Contents> {
        let path = dir.join(BACKUP_NAME);
        let file = open_plain(env, &path).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => invalid(format!(
                "{} is not a finished backup: it has no {BACKUP_NAME} file",
                dir.display()
            )),
            _ => e,
        })?;
        // counted as it is read: the length a file claims can be wrong
        let mut bytes = Vec::new();
        file.take(MAX_LIST + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_LIST {
            return Err(invalid(format!("{} is too big", path.display())));
        }
        String::from_utf8(bytes)
            .map_err(|_| "it isn't text".to_owned())
            .and_then(|text| Contents::parse(&text))
            .map_err(|why| invalid(format!("can't use {}: {why}", path.display())))
    }

    fn info(&self) -> BackupInfo {
        BackupInfo {
            tables: self.tables.len(),
            bytes: self.tables.iter().map(|t| t.size).sum(),
        }
    }
}

fn copy_path(backup: &Path, id: u64) -> PathBuf {
    backup.join(TABLES).join(format!("{id:06}.table"))
}

fn invalid(why: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

fn in_file(path: &Path, e: io::Error) -> io::Error {
    io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

// ── files ──

// Makes `dir` if it is missing, and takes it over: it must hold nothing but
// what an earlier attempt that failed cleanly leaves (the lock and an empty
// tables folder).
fn claim_empty(env: &EnvRef, dir: &Path) -> io::Result<Box<dyn EnvLock>> {
    let new: Vec<bool> = dir.ancestors().map(|p| !env.exists(p)).collect();
    // looked at before locking too, so a refusal leaves no LOCK behind
    if !new[0] {
        only_ours(env, dir)?;
    }
    env.create_dir_all(dir).map_err(|e| in_file(dir, e))?;
    let lock = env.lock_file(&dir.join(LOCK)).map_err(|e| match e.kind() {
        io::ErrorKind::WouldBlock => {
            io::Error::new(e.kind(), format!("{} is in use", dir.display()))
        }
        _ => in_file(dir, e),
    })?;
    only_ours(env, dir)?;
    // The folders' own names, outermost first. The ones that were already
    // there too: an earlier attempt may have made them and stopped before
    // this. A parent this user can't open isn't one it made anything in.
    for (path, new) in dir.ancestors().zip(new).collect::<Vec<_>>().iter().rev() {
        if path.file_name().is_none() {
            continue;
        }
        match env.sync_dir(path) {
            Err(e) if !new && e.kind() == io::ErrorKind::PermissionDenied => {}
            // above `dir`, on something that can't be synced
            Err(_) if !new && *path != dir => {}
            done => done.map_err(|e| in_file(path, e))?,
        }
    }
    Ok(lock)
}

fn only_ours(env: &EnvRef, dir: &Path) -> io::Result<()> {
    let files = |dir: &Path| {
        let mut files = env.read_dir(dir).map_err(|e| in_file(dir, e))?;
        files.retain(|p| !is_mac_metadata(p));
        Ok::<_, io::Error>(files)
    };
    for path in files(dir)? {
        let ours = path == dir.join(LOCK)
            || (path == dir.join(TABLES) && files(&path).is_ok_and(|v| v.is_empty()));
        if !ours {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is not empty", dir.display()),
            ));
        }
    }
    Ok(())
}

// On a drive that can't hold a file's attributes (ExFAT, FAT), macOS puts
// them in a second file next to it: `._LOCK` beside `LOCK`.
fn is_mac_metadata(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.as_encoded_bytes().starts_with(b"._"))
}

// A backup may come from someone else, with a device or a pipe where a file
// should be: those can be read forever, or never.
fn open_plain(env: &EnvRef, path: &Path) -> io::Result<Box<dyn EnvFile>> {
    if !env.is_plain_file(path)? {
        return Err(invalid(format!("{} is not a file", path.display())));
    }
    env.open_read(path)
}

// Reads `path`, writing it to `to` if given. Returns its size and SHA-256.
// The copy is synced. `size` is what it should be: a longer file is read one
// byte past that, enough to show it is wrong, however long it is.
fn hash_file(env: &EnvRef, path: &Path, size: u64, to: Option<&Path>) -> io::Result<(u64, String)> {
    let mut from = open_plain(env, path)
        .map_err(|e| in_file(path, e))?
        .take(size.saturating_add(1));
    let mut out = match to {
        Some(to) => Some((env.create_truncate(to).map_err(|e| in_file(to, e))?, to)),
        None => None,
    };
    let mut buffer = vec![0u8; COPY_BUFFER];
    let mut hash = Sha256::new();
    let mut size = 0u64;
    loop {
        let n = match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(in_file(path, e)),
        };
        hash.update(&buffer[..n]);
        size += n as u64;
        if let Some((file, to)) = &mut out {
            file.write_all(&buffer[..n]).map_err(|e| in_file(to, e))?;
        }
    }
    if let Some((file, to)) = &out {
        file.sync_all().map_err(|e| in_file(to, e))?;
    }
    Ok((size, hex(&hash.finish())))
}

// Every record, and their order, so a table that was already damaged is found
// now and not on the day the backup is needed.
fn check_table(env: &EnvRef, path: &Path) -> io::Result<SSTable> {
    let table = SSTable::open(env, path)?;
    let mut last: Option<String> = None;
    for entry in table.iter_entries()? {
        let (key, _) = entry?;
        if last.is_some_and(|last| last >= key) {
            return Err(invalid("its keys are out of order".into()));
        }
        last = Some(key);
    }
    Ok(table)
}

// Where `path` is, or will be once it is made: `..` and links resolved for
// the part that exists. The rest can't hold links yet, unless it climbs back
// out with `..`, which is refused.
fn real_path(env: &EnvRef, path: &Path) -> io::Result<PathBuf> {
    let there = path
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && env.exists(p));
    let (mut real, rest) = match there {
        Some(p) => (env.real_path(p)?, path.strip_prefix(p).unwrap_or(path)),
        None if path.is_absolute() => (PathBuf::new(), path),
        None => (env.real_path(Path::new("."))?, path),
    };
    for part in rest.components() {
        match part {
            Component::ParentDir => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{} goes through a folder that doesn't exist",
                        path.display()
                    ),
                ));
            }
            Component::CurDir => {}
            part => real.push(part),
        }
    }
    Ok(real)
}

// ── backup ──

/// Copies `snapshot` into `dest`. On an error, what was copied is deleted.
pub(crate) fn write(env: &EnvRef, snapshot: &Snapshot, dest: &Path) -> io::Result<BackupInfo> {
    if real_path(env, dest)?.starts_with(real_path(env, &snapshot.dir)?) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is inside the database's own directory", dest.display()),
        ));
    }
    let _lock = claim_empty(env, dest)?;
    let written = write_files(env, snapshot, dest);
    if written.is_err() {
        // BACKUP first: without it the rest is not a backup
        let _ = env.remove_file(&dest.join(BACKUP_NAME));
        let _ = env.remove_file(&tmp_path(&dest.join(BACKUP_NAME)));
        for table in &snapshot.tables {
            let _ = env.remove_file(&copy_path(dest, table.id));
        }
    }
    written
}

fn write_files(env: &EnvRef, snapshot: &Snapshot, dest: &Path) -> io::Result<BackupInfo> {
    let folder = dest.join(TABLES);
    env.create_dir_all(&folder)?;
    let mut contents = Contents {
        next: snapshot.next,
        log: snapshot.log,
        tables: Vec::with_capacity(snapshot.tables.len()),
    };
    for table in &snapshot.tables {
        let to = copy_path(dest, table.id);
        let (size, sha256) = hash_file(env, &table.path, table.size, Some(&to))?;
        if size != table.size {
            return Err(invalid(format!(
                "{} is {size} bytes, not the {} it was written with",
                table.path.display(),
                table.size
            )));
        }
        check_table(env, &to).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("{} can't be backed up: {e}", table.path.display()),
            )
        })?;
        contents.tables.push(Entry {
            id: table.id,
            level: table.level,
            size,
            sha256,
        });
    }
    // the tables' names, then their folder's
    env.sync_dir(&folder.join(LOCK))?;
    env.sync_dir(&folder)?;
    // the commit point: from here on this is a backup
    let path = dest.join(BACKUP_NAME);
    write_tmp(env, &path, contents.encode().as_bytes()).map_err(|e| in_file(&path, e))?;
    install_tmp(env, &path)?;
    Ok(contents.info())
}

// ── restore ──

/// Reads all of the backup in `backup` and checks it against the checksums
/// it was written with. Changes nothing.
pub fn verify(env: &EnvRef, backup: &str) -> io::Result<BackupInfo> {
    Ok(check_all(env, Path::new(backup))?.info())
}

fn check_all(env: &EnvRef, backup: &Path) -> io::Result<Contents> {
    let contents = Contents::read(env, backup)?;
    for table in &contents.tables {
        check_copy(table, &copy_path(backup, table.id), |p| {
            hash_file(env, p, table.size, None)
        })?;
    }
    // and that together they are a database that opens
    let mut tables = Vec::with_capacity(contents.tables.len());
    for table in &contents.tables {
        let path = copy_path(backup, table.id);
        // the checksums say nobody changed it since it was listed, not that
        // what was listed is any good
        let sst = check_table(env, &path).map_err(|e| in_file(&path, e))?;
        tables.push((table.id, table.level, sst));
    }
    crate::lsm::build_levels(tables, &backup.join(TABLES))
        .map_err(|e| invalid(format!("can't use {}: {e}", backup.display())))?;
    Ok(contents)
}

fn check_copy(
    table: &Entry,
    path: &Path,
    read: impl FnOnce(&Path) -> io::Result<(u64, String)>,
) -> io::Result<()> {
    let (size, sha256) = read(path)?;
    if (size, &sha256) != (table.size, &table.sha256) {
        return Err(invalid(format!(
            "{} is damaged: it doesn't match its checksum",
            path.display()
        )));
    }
    Ok(())
}

/// Turns the backup in `backup` into a database in `dest`, which must be
/// missing or empty. The whole backup is checked before `dest` is touched.
///
/// Logins aren't part of a database directory, so they aren't in a backup:
/// keep a copy of the users file too.
///
/// If this is interrupted once copying has started, `dest` refuses to open;
/// delete it and restore again. Before that it holds no data.
pub fn restore(env: &EnvRef, backup: &str, dest: &str) -> io::Result<BackupInfo> {
    let (backup, dest) = (Path::new(backup), Path::new(dest));
    let contents = check_all(env, backup)?;
    let _lock = claim_empty(env, dest)?;
    // Tables without a manifest look like a database from before there was
    // one, and open would take whatever had been copied so far for all of
    // it. So the manifest comes first, as a note that open refuses, and the
    // real one replaces it at the end.
    let manifest = dest.join(MANIFEST_NAME);
    write_tmp(env, &manifest, crate::manifest::RESTORING).map_err(|e| in_file(&manifest, e))?;
    install_tmp(env, &manifest)?;
    let mut version = Version {
        next: contents.next,
        log: contents.log,
        ..Version::default()
    };
    for table in &contents.tables {
        let to = dest.join(sst_name(table.id));
        check_copy(table, &copy_path(backup, table.id), |from| {
            hash_file(env, from, table.size, Some(&to))
        })?;
        version.live.insert(table.id, table.level);
    }
    // syncs the folder too, and with it the tables' names
    Manifest::create(env, dest, version)?;
    Ok(contents.info())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, clippy::disallowed_types)]
mod tests;
