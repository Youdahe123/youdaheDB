//! The local admin login: generated on first run, kept in the app-data
//! folder with mode 0600, never logged.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// The user the app creates on first run.
pub const ADMIN: &str = "admin";

#[derive(Clone, Serialize, Deserialize)]
pub struct Credential {
    pub user: String,
    pub password: String,
}

// no Debug that could print the password by accident
impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credential")
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

impl Credential {
    /// A new admin login with 192 random bits, hex encoded.
    pub fn generate() -> io::Result<Credential> {
        let mut bytes = [0u8; 24];
        getrandom::fill(&mut bytes)
            .map_err(|e| io::Error::other(format!("no secure random source: {e}")))?;
        let password = bytes.iter().map(|b| format!("{b:02x}")).collect();
        Ok(Credential {
            user: ADMIN.to_string(),
            password,
        })
    }

    /// The saved login, or `None` if there isn't one (or it's unreadable).
    /// A symlink, or anything but a plain file, counts as none: it's never
    /// followed, and the next save replaces it with a real file.
    pub fn load(path: &Path) -> io::Result<Option<Credential>> {
        let Some(mut f) = open_no_follow(path)? else {
            return Ok(None);
        };
        make_private_file(&f)?;
        let mut text = String::new();
        if (&mut f).take(MAX_FILE).read_to_string(&mut text).is_err() {
            return Ok(None);
        }
        Ok(serde_json::from_str::<Credential>(&text)
            .ok()
            .filter(|c| !c.user.is_empty() && !c.password.is_empty()))
    }

    /// Writes a private temp file, fsyncs it and renames it over `path`, so
    /// a crash leaves the old login or the new one, never half of one.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let json = serde_json::to_string(self).map_err(io::Error::other)?;
        write_private(path, json.as_bytes())
    }

    /// Saves the login together with where the running server listens, so
    /// the SDKs' `Client.desktop()` needs no port. Written on every server
    /// start, the same atomic way as [`Credential::save`]; a clean stop
    /// saves the login alone again, so no stale port is left behind.
    pub fn publish(&self, path: &Path, port: u16, pid: u32, version: &str) -> io::Result<()> {
        let json = serde_json::to_string(&Published {
            user: &self.user,
            password: &self.password,
            port,
            pid,
            version,
        })
        .map_err(io::Error::other)?;
        write_private(path, json.as_bytes())
    }
}

/// credential.json as the SDKs read it.
#[derive(Serialize)]
struct Published<'a> {
    user: &'a str,
    password: &'a str,
    port: u16,
    pid: u32,
    version: &'a str,
}

/// The most of the file `load` reads; the real one is about 150 bytes.
const MAX_FILE: u64 = 64 * 1024;

/// Opens `path` for reading without following a symlink. `None` if it's
/// missing, a symlink, or not a plain file.
fn open_no_follow(path: &Path) -> io::Result<Option<fs::File>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Ok(None);
    }
    let f = match patiently(|| opts.open(path)) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(f.metadata()?.is_file().then_some(f))
}

/// chmod 600 on an open file (fchmod, so never through a symlink), and only
/// on a file this user owns. On Windows every such file was made by
/// [`create_private`], and the app-data folder is per user.
fn make_private_file(f: &fs::File) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let m = f.metadata()?;
        // SAFETY: geteuid has no preconditions and can't fail
        let me = unsafe { libc::geteuid() };
        if m.uid() == me && m.permissions().mode() & 0o777 != 0o600 {
            f.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = f;
    Ok(())
}

/// A temp name of this writer's own next to `path`, so two writers never
/// share one: `credential.<pid>.<n>.tmp`.
fn temp_path(path: &Path) -> std::path::PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    path.with_file_name(format!("{stem}.{}.{n}.tmp", std::process::id()))
}

/// Runs `op`, and on Windows tries again for up to a quarter of a second
/// while it is refused access. A file being replaced can't be opened for an
/// instant there, and one a program is reading may not be replaceable.
pub fn patiently<T>(op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_denied(if cfg!(windows) { 25 } else { 0 }, op)
}

fn retry_denied<T>(retries: u32, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..retries {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            done => return done,
        }
    }
    op()
}

/// Creates a new file only this user can open (mode 0600 on unix, an access
/// list with one entry on Windows), never through a symlink.
pub fn create_private(path: &Path) -> io::Result<fs::File> {
    #[cfg(windows)]
    return youdahedb_sys::create_private(path);
    #[cfg(not(windows))]
    {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(path)
    }
}

/// A private temp file of its own in the same folder (created new, so
/// never through a symlink), fsynced, renamed over `path` (which replaces
/// a symlink there rather than following it), then the folder fsynced: a
/// reader sees the old file or the new one.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // a temp file left by an app before 0.1.5 crashed mid-write
    let _ = fs::remove_file(path.with_extension("tmp"));
    let tmp = temp_path(path);
    let mut f = create_private(&tmp)?;
    let written = f.write_all(bytes).and_then(|_| f.sync_all()).and_then(|_| {
        drop(f);
        patiently(|| fs::rename(&tmp, path))
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// chmod 600 on `path` (unix), without following a symlink and only if
/// this user owns it. A symlink or a non-file is refused.
pub fn make_private(path: &Path) -> io::Result<()> {
    match open_no_follow(path)? {
        Some(f) => make_private_file(&f),
        None if fs::symlink_metadata(path).is_ok() => Err(io::Error::other(format!(
            "{} isn't a plain file",
            path.display()
        ))),
        None => Err(io::Error::from(io::ErrorKind::NotFound)),
    }
}

/// chmod 700 on the app-data folder (unix).
pub fn make_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ydb-cred-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn publish_adds_the_port_and_load_still_reads_the_login() {
        let dir = temp_dir("publish");
        let path = dir.join("credential.json");
        let cred = Credential::generate().unwrap();
        cred.save(&path).unwrap();
        cred.publish(&path, 54321, 99, "0.1.5").unwrap();

        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["user"], "admin");
        assert_eq!(v["password"], cred.password.as_str());
        assert_eq!(v["port"], 54321);
        assert_eq!(v["pid"], 99);
        assert_eq!(v["version"], "0.1.5");
        assert!(!dir.join("credential.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        #[cfg(windows)]
        assert!(youdahedb_sys::is_private(&fs::File::open(&path).unwrap()).unwrap());
        let back = Credential::load(&path).unwrap().unwrap();
        assert_eq!(back.password, cred.password);

        // a restart on a new port replaces the file whole
        cred.publish(&path, 40000, 100, "0.1.5").unwrap();
        let v: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["port"], 40000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn qa_the_folder_is_private() {
        let dir = temp_dir("qa-dir");
        make_private_dir(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn qa_a_symlink_at_the_temp_path_is_not_followed() {
        let dir = temp_dir("qa-tmplink");
        let victim = dir.join("victim");
        fs::write(&victim, "untouched").unwrap();
        std::os::unix::fs::symlink(&victim, dir.join("credential.tmp")).unwrap();
        let path = dir.join("credential.json");
        Credential::generate()
            .unwrap()
            .publish(&path, 1234, 1, "0.1.5")
            .unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(!fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(mode(&path), 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn qa_a_symlink_at_credential_json_is_replaced_not_followed() {
        let dir = temp_dir("qa-link");
        let victim = dir.join("victim");
        fs::write(&victim, "untouched").unwrap();
        let path = dir.join("credential.json");
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        Credential::generate()
            .unwrap()
            .publish(&path, 1234, 1, "0.1.5")
            .unwrap();
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        assert!(!fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn qa_load_does_not_chmod_through_a_symlink() {
        let dir = temp_dir("qa-loadlink");
        let victim = dir.join("victim");
        fs::write(&victim, "{}").unwrap();
        fs::set_permissions(&victim, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        let path = dir.join("credential.json");
        std::os::unix::fs::symlink(&victim, &path).unwrap();
        let _ = Credential::load(&path);
        assert_eq!(mode(&victim), 0o644, "load chmodded the symlink's target");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn qa_a_stale_temp_file_is_cleaned_up() {
        let dir = temp_dir("qa-stale");
        fs::write(dir.join("credential.tmp"), "half a login").unwrap();
        let path = dir.join("credential.json");
        Credential::generate()
            .unwrap()
            .publish(&path, 1234, 1, "0.1.5")
            .unwrap();
        assert!(!dir.join("credential.tmp").exists());
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("credential.json")]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_refusal_is_retried_and_not_forever() {
        let run = |fail: io::ErrorKind, times: u32| {
            let mut calls = 0;
            let r = retry_denied(3, || {
                calls += 1;
                if calls <= times {
                    Err(io::Error::from(fail))
                } else {
                    Ok(())
                }
            });
            (r.is_ok(), calls)
        };
        assert_eq!(run(io::ErrorKind::PermissionDenied, 2), (true, 3));
        assert_eq!(run(io::ErrorKind::PermissionDenied, 99), (false, 4));
        assert_eq!(run(io::ErrorKind::NotFound, 99), (false, 1));
    }

    #[test]
    fn qa_readers_never_see_a_partial_file_while_it_is_rewritten() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let dir = temp_dir("qa-race");
        let path = dir.join("credential.json");
        let cred = Credential::generate().unwrap();
        cred.publish(&path, 1, 1, "0.1.5").unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (path, stop) = (path.clone(), stop.clone());
                std::thread::spawn(move || {
                    let mut reads = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let text = patiently(|| fs::read_to_string(&path))
                            .expect("file vanished mid-rewrite");
                        let v: serde_json::Value = serde_json::from_str(&text)
                            .unwrap_or_else(|e| panic!("partial file {text:?}: {e}"));
                        assert!(v["port"].as_u64().unwrap() >= 1);
                        reads += 1;
                    }
                    reads
                })
            })
            .collect();
        for port in 1..=2000u16 {
            cred.publish(&path, port, port as u32, "0.1.5").unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        let total: u64 = readers.into_iter().map(|r| r.join().unwrap()).sum();
        assert!(total > 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn make_private_refuses_a_symlink_and_leaves_its_target() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mp-link");
        let victim = dir.join("victim");
        fs::write(&victim, "x").unwrap();
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
        let link = dir.join("projects.json");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(make_private(&link).is_err());
        assert_eq!(
            fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
            0o644
        );
        // a plain file of ours is still made private
        fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).unwrap();
        make_private(&victim).unwrap();
        assert_eq!(
            fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
