//! Whether the first-launch flow (black screen, intro, sign-in screen,
//! walkthrough) has been seen. Kept as a marker file, `intro-seen`, in the
//! app-data folder, so it survives a reset of the webview's storage.
//! Removing the file shows the whole flow again.
//!
//! Also the sign-in screen's links: the window asks for one by name and this
//! opens its fixed address in the system browser. The webview can't open
//! any other address this way.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The links on the sign-in screen, by the name the window uses.
pub const LINKS: &[(&str, &str)] = &[
    ("docs", "https://youdahedb.dev/docs.html"),
    ("github", "https://github.com/Youdahe123/youdaheDB"),
    (
        "protocol",
        "https://github.com/Youdahe123/youdaheDB/blob/main/docs/protocol.md",
    ),
    (
        "writeup",
        "https://news.algorythm.org/p/building-a-distributed-database-from",
    ),
];

pub fn link(name: &str) -> Option<&'static str> {
    LINKS.iter().find(|(n, _)| *n == name).map(|(_, url)| *url)
}

/// Opens `url` in the default browser with the OS's own opener. Only ever
/// called with an address from `LINKS`.
pub fn open_in_browser(url: &str) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("open");
    #[cfg(target_os = "windows")]
    let mut cmd = {
        // `start` is a cmd builtin; the empty string is the window title
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.args(["/C", "start", ""]);
        // CREATE_NO_WINDOW: no console flashes up
        c.creation_flags(0x0800_0000);
        c
    };
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let mut cmd = Command::new("xdg-open");
    cmd.arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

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

    #[test]
    fn links_are_fixed_https_addresses() {
        assert_eq!(
            link("github"),
            Some("https://github.com/Youdahe123/youdaheDB")
        );
        assert_eq!(link("https://example.com"), None);
        assert_eq!(link(""), None);
        for (_, url) in LINKS {
            assert!(url.starts_with("https://"));
            // nothing a shell or `start` would read as more than one argument
            assert!(!url.contains(|c: char| c.is_whitespace() || "&|^\"<>".contains(c)));
        }
    }
}
