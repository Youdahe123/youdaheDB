//! The local admin login: generated on first run, kept in the app-data
//! folder with mode 0600, never logged.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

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
    pub fn load(path: &Path) -> io::Result<Option<Credential>> {
        let text = match fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        make_private(path)?;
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
    /// start, the same atomic way as [`Credential::save`]; a quit leaves
    /// it, and its stale port just refuses connections.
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

/// A mode-0600 temp file in the same folder, fsynced, renamed over `path`,
/// then the folder fsynced: a reader sees the old file or the new one.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    #[cfg(unix)]
    if let Some(dir) = path.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// chmod 600 (unix). On Windows the app-data folder is already per user.
pub fn make_private(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode() & 0o777;
        if mode != 0o600 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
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
                        let text = fs::read_to_string(&path).expect("file vanished mid-rewrite");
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
}
