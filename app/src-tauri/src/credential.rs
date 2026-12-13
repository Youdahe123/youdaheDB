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
        let json = serde_json::to_string(self).map_err(io::Error::other)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        #[cfg(unix)]
        if let Some(dir) = path.parent() {
            fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }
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
