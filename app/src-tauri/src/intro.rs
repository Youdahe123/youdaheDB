//! Also the welcome screen's links: the window asks for one by name and this
//! opens its fixed address in the system browser. The webview can't open
//! any other address this way.

use std::io;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

/// What the welcome line sounds like: speech engines read "youdaheDB" as
/// one odd word, so the name is split. The window shows the written form.
pub const WELCOME_SPOKEN: &str = "Build cool shit. Thanks for choosing youdahe D B.";

// the voice still speaking, so a replay stops it instead of talking over it
static SPEAKING: Mutex<Option<Child>> = Mutex::new(None);

/// Speaks the welcome line with macOS's own `say`, in the background. The
/// text is fixed: the window can't make it say anything else. Elsewhere
/// it's unsupported and the window falls back to the web speech API.
pub fn speak_welcome() -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        let mut now = SPEAKING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut old) = now.take() {
            let _ = old.kill();
            let _ = old.wait();
        }
        let child = Command::new("/usr/bin/say")
            .arg(WELCOME_SPOKEN)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        *now = Some(child);
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = &SPEAKING;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no system voice",
        ))
    }
}

/// The links on the welcome screen, by the name the window uses.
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

#[cfg(test)]
mod tests {
    use super::*;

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
