//! Whether the first-launch intro and walkthrough have been seen. Kept as a
//! marker file, `intro-seen`, in the app-data folder, so it survives a reset
//! of the webview's storage. Removing the file shows the intro again.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub struct Intro {
    path: PathBuf,
}

impl Intro {
    pub fn new(app_dir: &Path) -> Intro {
        Intro {
            path: app_dir.join("intro-seen"),
        }
    }

    pub fn seen(&self) -> bool {
        self.path.exists()
    }

    pub fn set_seen(&self, seen: bool) -> io::Result<()> {
        if seen {
            if let Some(dir) = self.path.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&self.path, b"1\n")
        } else {
            match fs::remove_file(&self.path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                r => r,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_round_trip() {
        let dir = std::env::temp_dir().join(format!("ydb-intro-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let intro = Intro::new(&dir);
        assert!(!intro.seen());
        intro.set_seen(true).unwrap();
        assert!(intro.seen());
        intro.set_seen(false).unwrap();
        assert!(!intro.seen());
        // clearing twice is fine
        intro.set_seen(false).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
